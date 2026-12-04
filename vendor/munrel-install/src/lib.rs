// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! # munrel-install
//!
//! Turns downloaded artifacts into an installed resource. This crate owns
//! **staging** and **installation**; it delegates every byte transfer to
//! `munrel-download` and never touches that crate's work directory.
//!
//! ```text
//! ResourceDescriptor ─▶ request() ─▶ downloads queued (destination = staging/<id>/artifacts/…)
//!                                        │  DownloadEvent::Completed (matched on our own metadata)
//!                                        ▼
//!                                     Staged ─▶ Installing (plan steps / custom installer, sandboxed)
//!                                        ▼
//!                                  Validating ─▶ commit (atomic rename onto the target) ─▶ Installed
//! ```
//!
//! ```no_run
//! # async fn demo(downloads: munrel_download::DownloadManager) -> Result<(), munrel_install::InstallError> {
//! use munrel_install::{
//!     ArtifactDescriptor, InstallPlan, InstallStep, InstallTarget, InstallationManager,
//!     InstallationStrategy, PathRef, ResourceDescriptor,
//! };
//!
//! let manager = InstallationManager::builder()
//!     .staging_root("/tmp/app/staging")
//!     .installation_root("/tmp/app/resources")
//!     .downloads(downloads)
//!     .build()
//!     .await?;
//!
//! let descriptor = ResourceDescriptor {
//!     resource_id: "dataset-v1".into(),
//!     display_name: "Dataset v1".into(),
//!     artifacts: vec![ArtifactDescriptor::new("bundle", "https://example.com/dataset.zip", "dataset.zip")],
//!     target: InstallTarget::directory("/tmp/app/resources/dataset-v1"),
//!     strategy: InstallationStrategy::Plan {
//!         plan: InstallPlan::new(vec![
//!             InstallStep::Extract {
//!                 archive: PathRef::artifact("bundle"),
//!                 into: PathRef::target_root(),
//!                 format: munrel_install::ArchiveFormat::Auto,
//!                 strip_components: 0,
//!             },
//!             InstallStep::VerifyDirectory { path: PathRef::target_root(), required_entries: vec!["index.json".into()] },
//!         ]),
//!     },
//!     metadata: serde_json::Value::Null,
//! };
//! let id = manager.request(descriptor).await?;
//! # let _ = id; Ok(()) }
//! ```
//!
//! ## Ownership
//!
//! ```text
//! <staging_root>/
//!     installations.json          every installation + the installed registry
//!     <installation-id>/
//!         artifacts/              downloads land here (the download manager's destination)
//!         work/                   scratch for steps / custom installers
//!         commit/                 the transactional target, renamed onto the final path at the end
//! ```
//!
//! Failure keeps `artifacts/` so `retry` can skip the downloads; success and
//! cancel remove the whole `<installation-id>/` directory.
//!
//! ## Describing a resource
//!
//! Nothing in this crate knows what a model is. A *resource* is any set of
//! files that must be fetched and turned into a final on-disk layout: a
//! dictionary, an icon pack, a WASM plugin, a licence bundle. You describe it
//! once with a [`ResourceDescriptor`]:
//!
//! - [`ArtifactDescriptor`] — one file to fetch, keyed by an `id` that plan
//!   steps refer to. `required: false` lets the installation proceed without
//!   it (an optional CoreML companion, a nice-to-have preview image).
//! - [`InstallTarget`] — where the resource ends up, and whether it is a
//!   single [`InstallTargetKind::File`] or a whole
//!   [`InstallTargetKind::Directory`]. It must sit strictly inside one of the
//!   manager's `installation_root`s.
//! - [`InstallationStrategy`] — either a declarative
//!   [`InstallPlan`] of [`InstallStep`]s (level 1, covers almost everything)
//!   or a named [`ResourceInstaller`] (level 2, arbitrary logic).
//!
//! Steps address files through [`PathRef`], and only through it:
//!
//! | `PathRef` | resolves to | typical use |
//! |---|---|---|
//! | `Artifact { id }` | `staging/<id>/artifacts/<file_name>` | the bytes you fetched |
//! | `Work { path }` | `staging/<id>/work/<path>` | scratch: unpack, inspect, rebuild |
//! | `Target { path }` | the commit copy of the final target | what gets installed |
//!
//! `Target` is the important one: it *never* points at the real destination
//! while the plan runs. For a `File` target only the empty path is legal
//! (`PathRef::target_root()` **is** the file); for a `Directory` target,
//! `PathRef::target("sub/dir")` addresses inside it. Every relative path is
//! resolved through [`paths::resolve_within`], so `..`, absolute paths and
//! archive entries escaping their destination are rejected in one place.
//!
//! ## Example: a non-model resource
//!
//! ```no_run
//! # async fn demo(manager: munrel_install::InstallationManager) -> Result<(), munrel_install::InstallError> {
//! use munrel_install::*;
//!
//! let dictionaries = ResourceDescriptor {
//!     resource_id: "dictionary:fr-FR".into(),
//!     display_name: "French dictionary".into(),
//!     artifacts: vec![
//!         ArtifactDescriptor::new("pack", "https://cdn.example.com/fr-FR.tar.gz", "fr-FR.tar.gz")
//!             .with_expected_size(4_812_004),
//!         ArtifactDescriptor::new("preview", "https://cdn.example.com/fr-FR.png", "preview.png")
//!             .optional(),
//!     ],
//!     target: InstallTarget::directory("/home/u/.munrel/dictionaries/fr-FR"),
//!     strategy: InstallationStrategy::Plan {
//!         plan: InstallPlan::new(vec![
//!             InstallStep::Extract {
//!                 archive: PathRef::artifact("pack"),
//!                 into: PathRef::target_root(),
//!                 format: ArchiveFormat::Auto,
//!                 strip_components: 1,
//!             },
//!             InstallStep::WriteFile {
//!                 path: PathRef::target("INSTALLED_BY"),
//!                 contents: "munrel-install\n".into(),
//!             },
//!             InstallStep::VerifyDirectory {
//!                 path: PathRef::target_root(),
//!                 required_entries: vec!["words.trie".into()],
//!             },
//!         ]),
//!     },
//!     metadata: serde_json::json!({ "locale": "fr-FR" }),
//! };
//!
//! let id = manager.request(dictionaries).await?;
//! let mut events = manager.subscribe();
//! while let Ok(event) = events.recv().await {
//!     match event {
//!         InstallationEvent::Installed { id: done, target, .. } if done == id => {
//!             println!("ready at {}", target.display());
//!             break;
//!         }
//!         InstallationEvent::Failed { id: done, error, .. } if done == id => {
//!             eprintln!("{}", error.message);
//!             break;
//!         }
//!         _ => {}
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! ## Lifecycle guarantees
//!
//! - **Nothing partial is ever visible.** Steps write into `commit/`; the
//!   final target changes once, by rename, at the very end. A commit that
//!   cannot land restores the previous target and reports `Failed`.
//! - **A run is idempotent.** `work/` and `commit/` are rebuilt from the
//!   artifacts on every attempt, which is what makes `retry` and crash
//!   recovery safe.
//! - **Failure is cheap to recover from.** `InstallationError::retryable_from_staging`
//!   tells you whether [`InstallationManager::retry`] will re-run from the
//!   already-downloaded artifacts or has to fetch again.
//! - **"Installed?" has one answer**: the [`InstalledResource`] registry in
//!   `installations.json` — never a marker file inside the target.
//!   [`InstallationManager::adopt`] registers a resource that was installed
//!   outside the engine.
//!
//! ## Custom installers and validators
//!
//! Register them by name on an [`InstallerRegistry`] handed to the builder.
//! A [`ResourceInstaller`] receives an [`InstallContext`] with the staging
//! directories, the descriptor, a cancellation token and a progress
//! reporter; it produces `ctx.commit_target` and the manager commits it. An
//! installer that patches an *already installed* resource in place writes to
//! `ctx.final_target` instead, leaves `commit_target` absent — the manager
//! then commits nothing — and implements `remove()` to own its uninstall.
//! A [`ResourceValidator`], run by `InstallStep::Validate`, answers "can this
//! actually be loaded?" against the staged copy, before it is committed.

mod archive;
mod commit;
mod context;
mod error;
mod event;
mod executor;
mod fsutil;
mod manager;
mod orchestrator;
pub mod paths;
mod persist;
mod staging;
mod types;

pub use munrel_download;
/// Re-exported so a consumer can build the [`InstallContext`]'s
/// `CancellationToken` — in its own tests, or around its own installers —
/// without depending on `tokio-util` directly, and without risking a
/// *different* version of it than the one this crate's traits are typed
/// against.
pub use tokio_util;

pub use archive::ArchiveLimits;
pub use context::{
    InstallContext, InstallerRegistry, ProgressReporter, ResourceInstaller, ResourceValidator,
};
pub use error::InstallError;
pub use event::InstallationEvent;
pub use manager::InstallationManagerBuilder;
pub use types::{
    ArchiveFormat, ArtifactDescriptor, ArtifactDownload, ArtifactDownloadState, Checksum,
    InstallPlan, InstallStep, InstallTarget, InstallTargetKind, Installation, InstallationError,
    InstallationId, InstallationProgress, InstallationStatus, InstallationStrategy,
    InstalledResource, PathRef, RequestOptions, ResourceDescriptor, StagingPolicy,
};

/// Clone-able handle to one installation engine instance. Every clone shares
/// the same state, the same event channel and the same background tasks.
#[derive(Clone)]
pub struct InstallationManager {
    pub(crate) inner: std::sync::Arc<manager::Inner>,
}
