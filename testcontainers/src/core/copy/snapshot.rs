use std::{
    collections::BTreeMap,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

use sha2::{Digest, Sha256};
use tokio::{fs::File as AsyncFile, io::AsyncRead};

use super::{
    append_tar_bytes, append_tar_file, run_blocking, CopyDataSource, CopyToContainer,
    CopyToContainerError,
};

/// An immutable copy archive whose content fingerprint and upload share one snapshot.
pub(crate) struct CopySnapshot {
    archive: File,
    digest: String,
}

impl CopySnapshot {
    pub(crate) async fn capture(copy: &CopyToContainer) -> Result<Self, CopyToContainerError> {
        let copy = copy.clone();
        run_blocking(move || Self::capture_blocking(&copy))
            .await
            .map_err(CopyToContainerError::IoError)?
    }

    pub(crate) fn digest(&self) -> &str {
        &self.digest
    }

    /// Transfer the captured payload to its single upload reader.
    pub(crate) fn into_reader(self) -> impl AsyncRead + Unpin + Send {
        AsyncFile::from_std(self.archive)
    }

    fn capture_blocking(copy: &CopyToContainer) -> Result<Self, CopyToContainerError> {
        let mut file = tempfile::tempfile().map_err(CopyToContainerError::IoError)?;
        {
            let mut archive = tar::Builder::new(&mut file);
            match &copy.source {
                CopyDataSource::Data(data) => {
                    append_tar_bytes(&mut archive, data, &copy.target)?;
                }
                CopyDataSource::File(source) => {
                    append_tar_file(&mut archive, source, &copy.target)?;
                }
            }
            archive.finish().map_err(CopyToContainerError::IoError)?;
        }
        file.flush().map_err(CopyToContainerError::IoError)?;
        file.seek(SeekFrom::Start(0))
            .map_err(CopyToContainerError::IoError)?;
        let digest = Self::archive_digest(&mut file).map_err(CopyToContainerError::IoError)?;
        file.seek(SeekFrom::Start(0))
            .map_err(CopyToContainerError::IoError)?;
        Ok(Self {
            archive: file,
            digest,
        })
    }

    fn archive_digest(reader: impl Read) -> io::Result<String> {
        let mut archive = tar::Archive::new(reader);
        let mut entries = BTreeMap::new();
        let mut buffer = [0; 8192];
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path_bytes().into_owned();
            let mut digest = Sha256::new();
            let header = entry.header();
            let entry_type = header.entry_type();
            digest.update([entry_type.as_byte()]);
            digest.update((header.mode()? & 0o7777).to_be_bytes());
            digest.update(numeric_field(header.uid(), &header.as_old().uid)?.to_be_bytes());
            digest.update(numeric_field(header.gid(), &header.as_old().gid)?.to_be_bytes());
            digest.update(header.size()?.to_be_bytes());
            let (major, minor) =
                if entry_type.is_character_special() || entry_type.is_block_special() {
                    (
                        header.device_major()?.unwrap_or(0),
                        header.device_minor()?.unwrap_or(0),
                    )
                } else {
                    (0, 0)
                };
            digest.update(major.to_be_bytes());
            digest.update(minor.to_be_bytes());
            let link_name = entry.link_name_bytes().unwrap_or_default();
            let link_length = u64::try_from(link_name.len()).map_err(io::Error::other)?;
            digest.update(link_length.to_be_bytes());
            digest.update(link_name.as_ref());
            // Timestamps do not define copied configuration, but the actual
            // upload retains them to match ordinary copy behavior.
            loop {
                let count = entry.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
            }
            entries.insert(path, digest.finalize());
        }
        let mut digest = Sha256::new();
        digest.update(b"testcontainers-prepared-copy-v1\0");
        for (path, entry_digest) in entries {
            let length = u64::try_from(path.len()).map_err(io::Error::other)?;
            digest.update(length.to_be_bytes());
            digest.update(path);
            digest.update(entry_digest);
        }
        Ok(format!("{:x}", digest.finalize()))
    }
}

// Byte-backed entries may leave UID/GID fields blank; Docker treats them as zero.
fn numeric_field(value: io::Result<u64>, field: &[u8]) -> io::Result<u64> {
    if field.iter().all(|&byte| byte == 0 || byte == b' ') {
        Ok(0)
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use std::{fs::File, path::PathBuf};

    use tokio::io::AsyncReadExt;

    use super::*;
    use crate::core::copy::CopyTargetOptions;

    #[tokio::test]
    async fn content_mode_and_destination_affect_identity() {
        let original = CopySnapshot::capture(&CopyToContainer::new("content", "/data"))
            .await
            .unwrap();
        for copy in [
            CopyToContainer::new("different", "/data"),
            CopyToContainer::new("content", "/other"),
            CopyToContainer::new("content", CopyTargetOptions::new("/data").with_mode(0o600)),
        ] {
            assert_ne!(
                original.digest(),
                CopySnapshot::capture(&copy).await.unwrap().digest()
            );
        }
    }

    #[tokio::test]
    async fn directories_are_independent_of_creation_order() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        for name in ["z.txt", "a.txt"] {
            std::fs::write(first.path().join(name), name).unwrap();
        }
        for name in ["a.txt", "z.txt"] {
            std::fs::write(second.path().join(name), name).unwrap();
        }
        #[cfg(unix)]
        for (directory, seconds) in [(first.path(), 1), (second.path(), 100)] {
            let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
            std::fs::File::open(directory)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        let first = CopySnapshot::capture(&CopyToContainer::new(first.path(), "/data"))
            .await
            .unwrap();
        let second = CopySnapshot::capture(&CopyToContainer::new(second.path(), "/data"))
            .await
            .unwrap();
        assert_eq!(first.digest(), second.digest());
        let mut archive = tar::Archive::new(first.archive);
        let mut paths = archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap().path().unwrap().into_owned())
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            [
                PathBuf::from("data"),
                PathBuf::from("data/a.txt"),
                PathBuf::from("data/z.txt")
            ]
        );
    }

    #[tokio::test]
    async fn upload_uses_original_snapshot_after_source_changes() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::write(&source, "original").unwrap();
        let copy = CopyToContainer::new(source.clone(), "/data");
        let snapshot = CopySnapshot::capture(&copy).await.unwrap();
        let original_digest = snapshot.digest().to_owned();
        std::fs::write(source, "changed").unwrap();
        let changed = CopySnapshot::capture(&copy).await.unwrap();
        assert_ne!(snapshot.digest(), changed.digest());
        let mut bytes = Vec::new();
        snapshot
            .into_reader()
            .read_to_end(&mut bytes)
            .await
            .unwrap();
        assert_eq!(
            CopySnapshot::archive_digest(io::Cursor::new(&bytes)).unwrap(),
            original_digest
        );
        let mut archive = tar::Archive::new(io::Cursor::new(bytes));
        let mut entry = archive.entries().unwrap().next().unwrap().unwrap();
        let mut contents = String::new();
        Read::read_to_string(&mut entry, &mut contents).unwrap();
        assert_eq!(contents, "original");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_permissions_and_dereferenced_symlinks_are_preserved() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::write(&source, "content").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o640)).unwrap();
        let first = CopySnapshot::capture(&CopyToContainer::new(source.clone(), "/data"))
            .await
            .unwrap();
        let link = directory.path().join("link");
        symlink(&source, &link).unwrap();
        let followed = CopySnapshot::capture(&CopyToContainer::new(link, "/data"))
            .await
            .unwrap();
        assert_eq!(first.digest(), followed.digest());
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        let changed = CopySnapshot::capture(&CopyToContainer::new(source, "/data"))
            .await
            .unwrap();
        assert_ne!(first.digest(), changed.digest());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn upload_preserves_the_metadata_of_ordinary_copy() {
        use std::collections::BTreeMap;

        fn numeric_field(value: io::Result<u64>, field: &[u8]) -> u64 {
            if field.iter().all(|&byte| byte == 0 || byte == b' ') {
                0
            } else {
                value.unwrap()
            }
        }

        fn metadata(bytes: &[u8]) -> BTreeMap<PathBuf, (u32, u64, u64, u64)> {
            tar::Archive::new(io::Cursor::new(bytes))
                .entries()
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let header = entry.header();
                    (
                        entry.path().unwrap().into_owned(),
                        (
                            header.mode().unwrap(),
                            numeric_field(header.uid(), &header.as_old().uid),
                            numeric_field(header.gid(), &header.as_old().gid),
                            numeric_field(header.mtime(), &header.as_old().mtime),
                        ),
                    )
                })
                .collect()
        }

        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("file");
        std::fs::write(&source, "private").unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1234);
        for path in [directory.path(), source.as_path()] {
            File::open(path)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
        }
        for path in [directory.path(), source.as_path()] {
            let copy = CopyToContainer::new(path, "/data");
            let ordinary = copy.tar().await.unwrap();
            let snapshot = CopySnapshot::capture(&copy).await.unwrap();
            let mut upload = Vec::new();
            snapshot
                .into_reader()
                .read_to_end(&mut upload)
                .await
                .unwrap();
            assert_eq!(metadata(&ordinary), metadata(&upload));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn directory_fifo_matches_ordinary_copy() {
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("pipe");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let copy = CopyToContainer::new(directory.path(), "/data");
        let ordinary = copy.tar().await.unwrap();
        let snapshot = CopySnapshot::capture(&copy).await.unwrap();
        let mut upload = Vec::new();
        snapshot
            .into_reader()
            .read_to_end(&mut upload)
            .await
            .unwrap();
        let mut ordinary_archive = tar::Archive::new(io::Cursor::new(ordinary));
        let mut snapshot_archive = tar::Archive::new(io::Cursor::new(upload));
        let ordinary = ordinary_archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.path().unwrap() == std::path::Path::new("data/pipe"))
            .unwrap();
        let snapshot = snapshot_archive
            .entries()
            .unwrap()
            .map(|entry| entry.unwrap())
            .find(|entry| entry.path().unwrap() == std::path::Path::new("data/pipe"))
            .unwrap();
        assert_eq!(ordinary.header().as_bytes(), snapshot.header().as_bytes());
        assert!(snapshot.header().entry_type().is_fifo());
    }

    #[test]
    fn different_devices_have_different_fingerprints() {
        fn fingerprint(major: u32, minor: u32) -> String {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Char);
            header.set_size(0);
            header.set_mode(0o600);
            header.set_device_major(major).unwrap();
            header.set_device_minor(minor).unwrap();
            let mut archive = tar::Builder::new(Vec::new());
            archive
                .append_data(&mut header, "device", io::empty())
                .unwrap();
            let bytes = archive.into_inner().unwrap();
            CopySnapshot::archive_digest(io::Cursor::new(bytes)).unwrap()
        }
        let first = fingerprint(1, 3);
        assert_ne!(first, fingerprint(1, 5));
        assert_ne!(first, fingerprint(2, 3));
    }
}
