# Files and Mounts

Rust Testcontainers lets you seed container filesystems before startup, collect artifacts produced inside containers, and bind host paths at runtime.

## Copying Files Into Containers (Before Startup)

Use `ImageExt::with_copy_to` to stage files or directories before the container starts. Content can come from raw bytes or host paths:

```rust
// Example: copying inline bytes and directories into a container
use testcontainers::{core::WaitFor, GenericImage, ImageExt};

let project_assets = std::path::Path::new("tests/fixtures/assets");
let image = GenericImage::new("alpine", "latest")
    .with_wait_for(WaitFor::seconds(1))
    .with_copy_to("/opt/app/config.yaml", br#"mode = "test""#)
    .with_copy_to("/opt/app/assets", project_assets);
```

Everything is packed into a TAR archive, preserving nested directories. Sources
implement `Into<CopyDataSource>`: use `Path` / `PathBuf` for host files and
directories, or `Vec<u8>`, `String`, static strings, and static byte slices or
arrays for contents. `include_bytes!` can be passed directly without `.to_vec()`.
A string such as `"./fixtures/secret.yaml"` is file contents; wrap it in
`Path::new(...)` to copy a host file. Non-static borrowed buffers need an owned
copy. Direct construction of `CopyDataSource::Data` now takes a `Cow`; see the
[0.28 to 0.29 migration guide](../migration/0.28-to-0.29.md#copy-sources).

Sparse files in directories are uploaded as regular entries for compatibility
with Docker. Archive size therefore reflects their logical file size, including
holes.

By default, the destination path inherits the mode of the source file on Unix hosts (or falls back to `0o644` elsewhere). Use `CopyTargetOptions` when you need to override per-copy metadata such as permissions:

```rust
use std::path::Path;
use testcontainers::{CopyTargetOptions, GenericImage, ImageExt};

let image = GenericImage::new("alpine", "latest")
    .with_copy_to(
        CopyTargetOptions::new("/opt/app/secret.yaml").with_mode(0o600),
        Path::new("./fixtures/secret.yaml"),
    )
    .with_copy_to(
        CopyTargetOptions::new("/opt/app/blob.bin").with_mode(0o640),
        br"raw bytes",
    );
```

`CopyTargetOptions::new` accepts a destination string. The `mode` override applies
to a single file or byte source; directory copies retain their entries' source
modes.

## Copying Files From Containers (After Execution)

Use `copy_file_from` to pull data produced inside the container:

```rust
// Example: copying a file from a running container to the host
use tempfile::tempdir;
use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

#[tokio::test]
async fn copy_example() -> anyhow::Result<()> {
    let container = GenericImage::new("alpine", "latest")
        .with_wait_for(WaitFor::message_on_stdout("result-file-ready"))
        .with_cmd([
            "sh",
            "-c",
            "echo '42' > /tmp/result.txt && echo result-file-ready && sleep 10",
        ])
        .start()
        .await?;

    let destination_dir = tempdir()?;
    let destination = destination_dir.path().join("result.txt");
    container
        .copy_file_from("/tmp/result.txt", destination.as_path())
        .await?;
    assert_eq!(tokio::fs::read_to_string(&destination).await?, "42\n");
    Ok(())
}
```

- `copy_file_from` streams file contents into any destination implementing `CopyFileFromContainer` (for example `&Path` or `&mut Vec<u8>`). When the requested path is not a regular file you’ll receive a `CopyFromContainerError`.
- Targets like `Vec<u8>` and filesystem paths overwrite existing data: vectors are cleared before writing, and files are truncated or recreated if they already exist.
- To capture the contents in memory:
  ```rust
  let mut bytes = Vec::new();
  container.copy_file_from("/tmp/result.txt", &mut bytes).await?;
  ```

The blocking `Container` type provides the same `copy_file_from` API.

## Using Mounts for Writable Workspaces

When a bind or tmpfs mount fits better than copy semantics, use the `Mount` helpers:

```rust
// Example: mounting a host directory for read/write access
use testcontainers::{core::{AccessMode, Mount}, GenericImage, ImageExt};

let mount = Mount::bind_mount("/var/tmp/integration-data", "/workspace")
    .with_access_mode(AccessMode::ReadWrite);

let image = GenericImage::new("python", "3.13")
    .with_mount(mount)
    .with_cmd(["python", "/workspace/run.py"]);
```

Bind mounts share host state directly. Tmpfs mounts create ephemeral in-memory storage useful for scratch data or caches.

## Selecting an Approach

- **Copy before startup** — for deterministic inputs.
- **Copy from containers** — to capture build artifacts, logs, or test fixtures produced during a run.
- **Use mounts** — when containers need to read/write large amounts of data efficiently without re-tarring.

Mixing these tools keeps tests hermetic (isolated and reproducible) while letting you inspect outputs locally.  
Document each choice in code so teammates know whether data is ephemeral (`tmpfs`), seeded once (`with_copy_to`), or captured for later assertions (`copy_file_from`).
