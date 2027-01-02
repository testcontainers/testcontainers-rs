use std::path::{Path, PathBuf};

use crate::compose::{
    client::{ComposeInterface, DownCommand, UpCommand},
    error::{ComposeError, Result},
};

#[derive(Debug)]
pub(crate) struct LocalComposeCli {
    compose_files: Vec<PathBuf>,
    working_dir: PathBuf,
}

impl LocalComposeCli {
    pub(super) fn new(compose_files: Vec<PathBuf>) -> Self {
        // `docker compose` runs in the directory of the first file, so when that path is relative,
        // the paths have to be resolved before the working directory changes. A later path that is not
        // a local file is left to compose: it can be a remote reference (`oci://`, git)
        let compose_files = if compose_files.first().is_some_and(|path| path.is_relative()) {
            compose_files
                .into_iter()
                .enumerate()
                .map(|(i, path)| {
                    if i == 0 || path.exists() {
                        std::path::absolute(&path).unwrap_or(path)
                    } else {
                        path
                    }
                })
                .collect()
        } else {
            compose_files
        };
        let working_dir = Self::extract_current_dir(&compose_files).to_path_buf();

        Self {
            compose_files,
            working_dir,
        }
    }

    fn extract_current_dir(compose_files: &[PathBuf]) -> &Path {
        compose_files
            .first()
            .and_then(|p| p.parent())
            .unwrap_or_else(|| Path::new("."))
    }
}

impl ComposeInterface for LocalComposeCli {
    async fn up(&self, command: UpCommand) -> Result<()> {
        let mut cmd = tokio::process::Command::new("docker");
        cmd.current_dir(self.working_dir.as_path())
            .arg("compose")
            .arg("--project-name")
            .arg(&command.project_name);

        for compose_file in &self.compose_files {
            cmd.arg("-f").arg(compose_file);
        }

        cmd.arg("up").arg("-d");

        if command.build {
            cmd.arg("--build");
        }

        if command.pull {
            cmd.arg("--pull").arg("always");
        }

        if command.wait {
            cmd.arg("--wait")
                .arg("--wait-timeout")
                .arg(command.wait_timeout.as_secs().to_string());
        }

        for (key, value) in &command.env_vars {
            cmd.env(key, value);
        }

        let output = cmd
            .output()
            .await
            .map_err(|e| ComposeError::Testcontainers(e.into()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            log::error!("docker compose up failed: {}", stderr);
            log::debug!("stdout: {}", stdout);
            return Err(ComposeError::Testcontainers(
                crate::TestcontainersError::other(format!(
                    "docker compose up exited with status {}: {}",
                    output.status, stderr
                )),
            ));
        }

        Ok(())
    }

    async fn down(&self, command: DownCommand) -> Result<()> {
        let mut cmd = tokio::process::Command::new("docker");
        cmd.current_dir(self.working_dir.as_path())
            .arg("compose")
            .arg("--project-name")
            .arg(&command.project_name)
            .arg("down");

        if command.volumes {
            cmd.arg("--volumes");
        }
        if command.rmi {
            cmd.arg("--rmi");
        }

        let output = cmd
            .output()
            .await
            .map_err(|e| ComposeError::Testcontainers(e.into()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            log::error!("docker compose down failed: {}", stderr);
            return Err(ComposeError::Testcontainers(
                crate::TestcontainersError::other(format!(
                    "docker compose down exited with status {}: {}",
                    output.status, stderr
                )),
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_compose_files_are_resolved_against_current_dir() -> anyhow::Result<()> {
        let current_dir = std::env::current_dir()?;

        let bare = LocalComposeCli::new(vec!["docker-compose.yml".into()]);
        assert_eq!(bare.working_dir, current_dir);
        assert_eq!(bare.compose_files, [current_dir.join("docker-compose.yml")]);

        let nested = LocalComposeCli::new(vec![
            "tests/docker-compose.yml".into(),
            "tests/test-compose.yml".into(),
        ]);
        assert_eq!(nested.working_dir, current_dir.join("tests"));
        assert_eq!(
            nested.compose_files,
            [
                current_dir.join("tests/docker-compose.yml"),
                current_dir.join("tests/test-compose.yml"),
            ]
        );

        Ok(())
    }

    #[test]
    fn relative_compose_file_after_an_absolute_one_is_kept() -> anyhow::Result<()> {
        let absolute = std::env::current_dir()?.join("tests/docker-compose.yml");
        let files = vec![absolute, "docker-compose.test.yml".into()];

        assert_eq!(LocalComposeCli::new(files.clone()).compose_files, files);

        Ok(())
    }

    #[test]
    fn remote_reference_after_a_relative_compose_file_is_kept() -> anyhow::Result<()> {
        let compose_files = LocalComposeCli::new(vec![
            "./docker-compose.yml".into(),
            "oci://localhost:5000/team/stack:latest".into(),
        ])
        .compose_files;

        assert_eq!(
            compose_files,
            [
                std::env::current_dir()?.join("docker-compose.yml"),
                "oci://localhost:5000/team/stack:latest".into(),
            ]
        );

        Ok(())
    }
}
