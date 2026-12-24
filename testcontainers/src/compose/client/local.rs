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
        // `docker compose` runs in `working_dir`, so relative paths would be resolved against it
        let compose_files: Vec<_> = compose_files
            .into_iter()
            .map(|path| std::path::absolute(&path).unwrap_or(path))
            .collect();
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
            "docker-compose.test.yml".into(),
        ]);
        assert_eq!(nested.working_dir, current_dir.join("tests"));
        assert_eq!(
            nested.compose_files,
            [
                current_dir.join("tests/docker-compose.yml"),
                current_dir.join("docker-compose.test.yml"),
            ]
        );

        Ok(())
    }
}
