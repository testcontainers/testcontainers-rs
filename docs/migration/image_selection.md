# Migrating image selection

This guide describes the API introduced by the image-selector refactoring. Use a
release containing these APIs; when using community modules, their re-exported
`testcontainers` dependency must also contain this change.

## What changes

| Area | Previous behavior | New behavior |
| --- | --- | --- |
| Image defaults | `Image::name()` and required `Image::tag()` | `name()` and canonical `selector()`; existing `tag()` implementations remain supported |
| Default tag | Every implementation supplied `tag()` | The legacy `tag()` default is `latest`; explicitly implement `selector()` or `tag()` for reproducible defaults |
| Digest-only selection | Required embedding a digest in a tag string | `ImageSelector::Digest` or `with_digest()` |
| Tag and digest | A string such as `7.4@sha256:...` | The same string still works; typed `TagAndDigest` and `with_tag_and_digest()` are also available |
| Overrides | Request stored a tag override | Request stores one whole selector override; the last selection setter wins |
| Repository override | `with_name()` | Still changes only the repository, preserving the complete selector |
| `GenericImage::tag()` | Returned the constructor's entire tag argument | Returns only the tag component, or an empty string for digest-only images |
| Module configuration after request setters | Configure the module first or add a module-specific workaround | `ContainerRequest::configure_image` transforms the module and retains request overrides |

## Existing callers

Ordinary tag-based calls and legacy composite inputs need no changes:

```rust
use testcontainers::{GenericImage, ImageExt};

let request = GenericImage::new("redis", "7.4@sha256:example")
    .with_name("registry.example:5000/mirror/redis");
assert_eq!(
    request.descriptor(),
    "registry.example:5000/mirror/redis:7.4@sha256:example",
);
```

Digests in this guide are illustrative. Supply a real digest including its
algorithm prefix (such as `sha256:`) before pulling or starting. Docker validates
references; constructors neither validate nor normalize their strings.

To select by digest without a tag:

```rust
use testcontainers::{GenericImage, core::ImageSelector};

let image = GenericImage::new_with_selector(
    "redis",
    ImageSelector::Digest("sha256:example".into()),
);
```

Each selection setter replaces the entire previous selection, including a
module's default pin:

```rust
use testcontainers::{GenericImage, ImageExt};

let request = GenericImage::new("redis", "7.4")
    .with_tag_and_digest("7.4", "sha256:example");
assert_eq!(request.descriptor(), "redis:7.4@sha256:example");
let request = request.with_digest("sha256:other");
assert_eq!(request.descriptor(), "redis@sha256:other");
let request = request.with_tag("8");
assert_eq!(request.descriptor(), "redis:8");
```

Image selection does not change reusable-container matching. When reuse finds an
existing container, selecting another tag or digest does not recreate it or
reconcile its image with the new selection. Choose a distinct reuse identity or
remove the old container when changing its image.

## Reading image selection

Code that uses `GenericImage::tag()` to recover a combined `tag@digest` must
migrate. Code that expects a tag on every image must handle digest-only selection.
Use `Image::selector()` to read an image's default selection. For a request,
use `image_reference()` or `descriptor()` to include overrides:

```rust
use testcontainers::{GenericImage, ImageExt, core::ImageSelector};

let request = GenericImage::new("redis", "7.4").with_digest("sha256:example");
let reference = request.image_reference();
assert_eq!(reference.repository(), "redis");
assert_eq!(reference.selector(), &ImageSelector::Digest("sha256:example".into()));
assert_eq!(request.descriptor(), "redis@sha256:example");
```

`request.image()` still exposes the underlying module, not the effective request
selection. Likewise, `container.image()` exposes module defaults. Do not use
`image().tag()` to infer which override was used to start a container.

## Module authors

Existing `Image` implementations can keep `name()` and `tag()` unchanged. The
default `selector()` interprets their tag, including legacy `tag@digest` strings.
An overridden `selector()` takes precedence over `tag()`. New modules can supply
only a selector and do not need a placeholder tag:

```rust
use testcontainers::{Image, core::{ImageSelector, WaitFor}};

struct Redis;
impl Image for Redis {
    fn name(&self) -> &str { "redis" }
    fn selector(&self) -> ImageSelector {
        ImageSelector::Digest("sha256:example".into())
    }
    fn ready_conditions(&self) -> Vec<WaitFor> { vec![] }
}
```

Use `Tag` or `TagAndDigest` instead to declare those defaults. Replacing `tag()`
with `selector()` is optional in this release. The legacy accessor does not
reconstruct overridden selections; migrate consumers to the selector API.

A module's custom `with_tag()` and tag field can be removed if they only served
to select the Docker image. Call the common `ImageExt::with_tag()` instead, and
use `configure_image` for subsequent module setters. This is an optional module
API migration: a custom `with_tag()` returning `Self` will instead return
`ContainerRequest<Self>`, so existing chains must be reordered or use the closure.
Similarly, a module convenience constructor such as `latest()` can return a
request made with `Self::default().with_tag("latest")`; that changes its return
type and must be released/documented by the module crate. The core PR does not
remove those module methods automatically.

The configuration closure consumes and returns the same module type. All request
overrides survive and continue to take precedence over changed module defaults.
Changing the module's internal version can still affect its commands or readiness
logic; module authors should retain version setters that serve those purposes.

Downstream types manually implementing `ImageExt` must implement the new
`with_digest` and `with_tag_and_digest` methods. Types using the existing blanket
implementation receive them automatically.
