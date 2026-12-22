// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Runs one installation: the plan steps (or a custom installer) inside the
//! staging sandbox, then the transactional commit.
//!
//! Two invariants shape the whole module:
//!
//! 1. **Nothing touches the final target before the commit.** `PathRef::Target`
//!    resolves inside `staging/<id>/commit`, so a plan that fails halfway has
//!    written nothing a user can see.
//! 2. **A run is idempotent.** `work/` and `commit/` are wiped before the
//!    first step, so re-running a failed installation from its staged
//!    artifacts always rebuilds the same tree — which is what makes crash
//!    recovery and `retry` safe.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio_util::sync::CancellationToken;

use crate::manager::Inner;
use crate::staging::StagingLayout;
use crate::{
    archive, commit, fsutil, paths, staging, InstallContext, InstallError, InstallStep,
    InstallTarget, InstallTargetKind, InstallationError, InstallationId, InstallationProgress,
    InstallationStatus, InstallationStrategy, InstalledResource, PathRef, ResourceDescriptor,
};

/// At most four intra-step progress events per second and per installation.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Path references
// ---------------------------------------------------------------------------

/// Every `PathRef` a step mentions (used by descriptor validation).
pub(crate) fn step_path_refs(step: &InstallStep) -> Vec<&PathRef> {
    match step {
        InstallStep::Move { from, to } | InstallStep::Copy { from, to } => vec![from, to],
        InstallStep::Extract { archive, into, .. } => vec![archive, into],
        InstallStep::CreateDirectory { path }
        | InstallStep::Delete { path }
        | InstallStep::VerifyFile { path, .. }
        | InstallStep::VerifyDirectory { path, .. }
        | InstallStep::WriteFile { path, .. } => vec![path],
        InstallStep::Validate { .. } => Vec::new(),
    }
}

/// Static checks: the artifact exists in the descriptor, relative paths stay
/// inside their root, and a `File` target only ever accepts the empty path.
pub(crate) fn validate_path_ref(
    descriptor: &ResourceDescriptor,
    reference: &PathRef,
) -> Result<(), InstallError> {
    match reference {
        PathRef::Artifact { id } => {
            if descriptor.artifact(id).is_none() {
                return Err(InstallError::InvalidDescriptor(format!(
                    "step references unknown artifact '{id}'"
                )));
            }
        }
        PathRef::Work { path } => {
            paths::resolve_within(Path::new("/work"), path)?;
        }
        PathRef::Target { path } => {
            if descriptor.target.kind == InstallTargetKind::File && !path.is_empty() {
                return Err(InstallError::InvalidDescriptor(format!(
                    "target is a file: PathRef::Target must use an empty path, got '{path}'"
                )));
            }
            paths::resolve_within(Path::new("/commit"), path)?;
        }
    }
    Ok(())
}

/// The three sandboxed roots a step may write into.
pub(crate) struct Sandbox {
    pub artifacts: PathBuf,
    pub work: PathBuf,
    /// `staging/<id>/commit` — the root `commit_target` lives in.
    pub commit: PathBuf,
    /// `commit/<final basename>` — the transactional target.
    pub commit_target: PathBuf,
    pub kind: InstallTargetKind,
}

impl Sandbox {
    pub fn new(layout: &StagingLayout, target: &InstallTarget) -> Result<Self, InstallError> {
        Ok(Self {
            artifacts: layout.artifacts.clone(),
            work: layout.work.clone(),
            commit: layout.commit.clone(),
            commit_target: layout.commit_target(target)?,
            kind: target.kind,
        })
    }

    /// Resolve a `PathRef` against the right root.
    ///
    /// `Target` is the subtle one: for a `File` target the commit path *is*
    /// the file, so only the empty path is legal; for a `Directory` target
    /// the path is relative to the committed directory.
    ///
    /// The lexical resolution is followed by a symlink check: once the
    /// resolved path's parent exists, it is canonicalized and must still be
    /// inside the sandbox root it was resolved against. A step that extracted
    /// (or moved in) a directory symlink therefore cannot make a *later* step
    /// write outside staging.
    pub fn resolve(
        &self,
        descriptor: &ResourceDescriptor,
        reference: &PathRef,
    ) -> Result<PathBuf, InstallError> {
        let (root, resolved) = match reference {
            PathRef::Artifact { id } => {
                let artifact = descriptor.artifact(id).ok_or_else(|| {
                    InstallError::InvalidDescriptor(format!("unknown artifact '{id}'"))
                })?;
                (
                    &self.artifacts,
                    paths::resolve_within(&self.artifacts, &artifact.file_name)?,
                )
            }
            PathRef::Work { path } => (&self.work, paths::resolve_within(&self.work, path)?),
            PathRef::Target { path } => match self.kind {
                InstallTargetKind::File => {
                    if path.is_empty() {
                        (&self.commit, self.commit_target.clone())
                    } else {
                        return Err(InstallError::InvalidDescriptor(format!(
                            "target is a file: PathRef::Target must use an empty path, got '{path}'"
                        )));
                    }
                }
                InstallTargetKind::Directory => (
                    &self.commit,
                    paths::resolve_within(&self.commit_target, path)?,
                ),
            },
        };
        ensure_parent_inside(root, &resolved)?;
        Ok(resolved)
    }
}

/// Symlink guard for a resolved step path: when both the sandbox root and the
/// path's parent are on disk, the parent must canonicalize inside the root.
/// Nothing is checked while either is still missing — the executor creates
/// them as it goes, and the check runs again on the next resolution.
fn ensure_parent_inside(root: &Path, resolved: &Path) -> Result<(), InstallError> {
    let Some(parent) = resolved.parent() else {
        return Ok(());
    };
    if !root.exists() || !parent.exists() {
        return Ok(());
    }
    paths::ensure_inside(root, parent)
}

// ---------------------------------------------------------------------------
// Progress
// ---------------------------------------------------------------------------

struct ProgressSlot {
    index: usize,
    count: usize,
    label: String,
    last_emit: Option<Instant>,
}

/// Turns step boundaries and intra-step percentages into
/// `InstallationEvent::StatusChanged` events, throttled to ~4/s.
pub(crate) struct ProgressSink {
    inner: Arc<Inner>,
    id: InstallationId,
    slot: Mutex<ProgressSlot>,
}

impl ProgressSink {
    fn new(inner: Arc<Inner>, id: InstallationId, count: usize) -> Self {
        Self {
            inner,
            id,
            slot: Mutex::new(ProgressSlot {
                index: 0,
                count,
                label: String::new(),
                last_emit: None,
            }),
        }
    }

    fn begin_step(&self, index: usize, label: &str) {
        let progress = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.index = index;
            slot.label = label.to_string();
            slot.last_emit = Some(Instant::now());
            InstallationProgress {
                step_index: slot.index,
                step_count: slot.count,
                step_label: slot.label.clone(),
                percent: None,
            }
        };
        self.inner.set_progress(&self.id, progress);
    }

    /// Intra-step report. Throttled, except for the terminal 100 %.
    fn report(&self, percent: Option<f32>, label: Option<&str>) {
        let progress = {
            let mut slot = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(label) = label {
                slot.label = label.to_string();
            }
            let final_tick = percent.is_some_and(|p| p >= 100.0);
            let recent = slot
                .last_emit
                .is_some_and(|last| last.elapsed() < PROGRESS_INTERVAL);
            if recent && !final_tick && label.is_none() {
                return;
            }
            slot.last_emit = Some(Instant::now());
            InstallationProgress {
                step_index: slot.index,
                step_count: slot.count,
                step_label: slot.label.clone(),
                percent,
            }
        };
        self.inner.set_progress(&self.id, progress);
    }

    fn reporter(self: &Arc<Self>) -> crate::ProgressReporter {
        let sink = self.clone();
        Arc::new(move |percent, label| sink.report(percent, label))
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Run one installation to completion. Never returns an error: every outcome
/// is written to the installation record and broadcast as an event.
pub(crate) async fn run(inner: Arc<Inner>, id: InstallationId, cancel: CancellationToken) {
    let Some(installation) = inner.installation(&id) else {
        tracing::warn!(installation_id = %id, "executor started for an unknown installation");
        return;
    };
    let descriptor = installation.descriptor;
    let resource_id = descriptor.resource_id.clone();

    // Two guards, in this order, before a single byte moves:
    //
    // 1. the token — a `cancel()` that landed between the reservation and
    //    this line has already cancelled it;
    // 2. `claim_installing` — the atomic `Staged|Installing|Validating →
    //    Installing` move. A `cancel()` that got there first left the
    //    installation `Cancelled`, and the claim then fails.
    //
    // Without both, a cancel arriving while `Staged` was being persisted was
    // simply overwritten by the executor forcing `Installing`.
    if cancel.is_cancelled() {
        tracing::info!(installation_id = %id, resource_id = %resource_id, "cancelled before installing");
        finish_cancelled(&inner, &id).await;
        return;
    }
    if !inner.claim_installing(&id) {
        tracing::info!(
            installation_id = %id,
            resource_id = %resource_id,
            status = ?inner.installation(&id).map(|i| i.status),
            "the installation moved on before the executor could claim it"
        );
        return;
    }
    tracing::info!(installation_id = %id, resource_id = %resource_id, "install_started");

    inner
        .set_status(&id, InstallationStatus::Installing, None)
        .await;

    let outcome = install(&inner, &id, &descriptor, &cancel).await;
    match outcome {
        Ok(()) => {}
        Err(InstallError::Cancelled) => {
            tracing::info!(installation_id = %id, resource_id = %resource_id, "cancelled");
            finish_cancelled(&inner, &id).await;
        }
        Err(err) => {
            let stage = inner
                .installation(&id)
                .map_or(InstallationStatus::Installing, |i| i.status);
            let retryable = artifacts_are_valid(&inner, &id, &descriptor).await;
            tracing::error!(
                installation_id = %id,
                resource_id = %resource_id,
                stage = %stage,
                error = %err,
                retryable_from_staging = retryable,
                "installation failed"
            );
            if let Ok(layout) = inner.layout(&id) {
                if let Err(err) = staging::drop_work_and_commit(&layout).await {
                    tracing::warn!(installation_id = %id, error = %err, "could not clear work/commit");
                }
            }
            inner
                .set_status(
                    &id,
                    InstallationStatus::Failed,
                    Some(InstallationError {
                        stage: if stage == InstallationStatus::Failed {
                            InstallationStatus::Installing
                        } else {
                            stage
                        },
                        message: err.to_string(),
                        retryable_from_staging: retryable,
                    }),
                )
                .await;
        }
    }
}

/// The happy path, from the staged artifacts to the registry entry.
async fn install(
    inner: &Arc<Inner>,
    id: &InstallationId,
    descriptor: &ResourceDescriptor,
    cancel: &CancellationToken,
) -> Result<(), InstallError> {
    let layout = inner.layout(id)?;
    staging::create(&layout).await?;
    staging::reset_work_and_commit(&layout).await?;
    let sandbox = Sandbox::new(&layout, &descriptor.target)?;

    let step_count = match &descriptor.strategy {
        InstallationStrategy::Plan { plan } => plan.steps.len().max(1),
        InstallationStrategy::Custom { .. } => 1,
    };
    let sink = Arc::new(ProgressSink::new(inner.clone(), id.clone(), step_count));

    match &descriptor.strategy {
        InstallationStrategy::Plan { plan } => {
            for (index, step) in plan.steps.iter().enumerate() {
                check_cancelled(cancel)?;
                sink.begin_step(index, step.label());
                tracing::debug!(installation_id = %id, step = index, op = step.label(), "step_started");
                run_step(
                    inner, id, descriptor, &sandbox, &layout, step, cancel, &sink,
                )
                .await
                .map_err(|err| match err {
                    InstallError::Cancelled => err,
                    other => InstallError::StepFailed {
                        step: index,
                        label: step.label().to_string(),
                        message: other.to_string(),
                    },
                })?;
                tracing::debug!(installation_id = %id, step = index, "step_completed");
            }
        }
        InstallationStrategy::Custom { installer, params } => {
            let implementation = inner.registry.installer(installer)?;
            sink.begin_step(0, "Installing");
            let ctx = context(
                id,
                descriptor,
                &layout,
                &sandbox,
                params.clone(),
                cancel.clone(),
                &sink,
            );
            implementation.install(&ctx).await?;
        }
    }
    check_cancelled(cancel)?;

    let produced = fsutil::exists(&sandbox.commit_target).await;
    let in_place = matches!(descriptor.strategy, InstallationStrategy::Custom { .. }) && !produced;
    if !produced && !in_place {
        return Err(InstallError::Commit(format!(
            "the plan produced nothing at '{}'",
            sandbox
                .commit_target
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        )));
    }

    if !in_place {
        let lock = inner.resource_lock(&descriptor.resource_id);
        let _guard = lock.lock().await;
        // Last look before the target changes. A custom installer checks the
        // token when it feels like it, and acquiring the resource lock can
        // wait behind another installation's commit — both are windows in
        // which a `cancel()` can land.
        check_cancelled(cancel)?;
        commit::commit(
            inner,
            id,
            &sandbox.commit_target,
            &descriptor.target,
            &inner.installation_roots,
        )
        .await?;
    } else {
        tracing::info!(
            installation_id = %id,
            resource_id = %descriptor.resource_id,
            "in-place custom installer: nothing to commit"
        );
    }

    inner.record_installed(InstalledResource {
        resource_id: descriptor.resource_id.clone(),
        display_name: descriptor.display_name.clone(),
        target: descriptor.target.clone(),
        installed_at: Utc::now(),
        installation_id: id.clone(),
        metadata: descriptor.metadata.clone(),
        artifact_checksums: descriptor.declared_checksums(),
    });

    if inner.policy.cleanup_on_success {
        if let Err(err) = staging::remove(&layout).await {
            tracing::warn!(installation_id = %id, error = %err, "could not clean staging after success");
        }
    } else if let Err(err) = staging::drop_work_and_commit(&layout).await {
        tracing::warn!(installation_id = %id, error = %err, "could not clear work/commit");
    }

    tracing::info!(
        installation_id = %id,
        resource_id = %descriptor.resource_id,
        target = %descriptor.target.path.display(),
        "installed"
    );
    inner
        .set_status(id, InstallationStatus::Installed, None)
        .await;
    Ok(())
}

/// Clear staging and settle on `Cancelled`. Idempotent: `cancel()` may have
/// stamped the status already, and `set_status` refuses to move out of a
/// terminal status anyway.
async fn finish_cancelled(inner: &Arc<Inner>, id: &InstallationId) {
    if let Ok(layout) = inner.layout(id) {
        if let Err(err) = staging::remove(&layout).await {
            tracing::warn!(installation_id = %id, error = %err, "could not clear staging");
        }
    }
    inner
        .set_status(id, InstallationStatus::Cancelled, None)
        .await;
}

fn check_cancelled(cancel: &CancellationToken) -> Result<(), InstallError> {
    if cancel.is_cancelled() {
        Err(InstallError::Cancelled)
    } else {
        Ok(())
    }
}

fn context(
    id: &InstallationId,
    descriptor: &ResourceDescriptor,
    layout: &StagingLayout,
    sandbox: &Sandbox,
    params: serde_json::Value,
    cancel: CancellationToken,
    sink: &Arc<ProgressSink>,
) -> InstallContext {
    InstallContext {
        installation_id: id.clone(),
        resource: descriptor.clone(),
        artifacts_dir: layout.artifacts.clone(),
        work_dir: layout.work.clone(),
        commit_target: sandbox.commit_target.clone(),
        final_target: descriptor.target.clone(),
        params,
        cancel,
        progress: sink.reporter(),
    }
}

/// Whether every *required* artifact is still present and valid in staging —
/// the meaning of `InstallationError::retryable_from_staging`.
async fn artifacts_are_valid(
    inner: &Arc<Inner>,
    id: &InstallationId,
    descriptor: &ResourceDescriptor,
) -> bool {
    let Ok(layout) = inner.layout(id) else {
        return false;
    };
    for artifact in descriptor.artifacts.iter().filter(|a| a.required) {
        let Ok(path) = staging::artifact_path(&layout, &artifact.file_name) else {
            return false;
        };
        // A declared artifact size is exact, not a minimum: `verify_file`'s
        // "at least" reading belongs to plan steps that only assert "not
        // empty".
        if fsutil::verify_artifact(&path, artifact.expected_size, artifact.checksum.as_ref())
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Steps
// ---------------------------------------------------------------------------

/// The source `PathRef` a step reads from, when it has exactly one.
fn step_source(step: &InstallStep) -> Option<&PathRef> {
    match step {
        InstallStep::Move { from, .. } | InstallStep::Copy { from, .. } => Some(from),
        InstallStep::Extract { archive, .. } => Some(archive),
        InstallStep::VerifyFile { path, .. } => Some(path),
        _ => None,
    }
}

/// Whether this step reads an **optional** artifact whose download did not
/// produce a file.
///
/// `required: false` means "the installation proceeds without it". A plan
/// that moves an optional CoreML companion into place must therefore not fail
/// the whole install when the companion 404s — the step is a no-op instead.
/// Only the artifact's own absence is tolerated: a missing *work* or *target*
/// path is still a real failure.
async fn skips_missing_optional_artifact(
    descriptor: &ResourceDescriptor,
    sandbox: &Sandbox,
    step: &InstallStep,
) -> Option<String> {
    let PathRef::Artifact { id } = step_source(step)? else {
        return None;
    };
    let artifact = descriptor.artifact(id)?;
    if artifact.required {
        return None;
    }
    let path = sandbox.resolve(descriptor, step_source(step)?).ok()?;
    if fsutil::exists(&path).await {
        return None;
    }
    Some(artifact.id.clone())
}

#[allow(clippy::too_many_arguments)]
async fn run_step(
    inner: &Arc<Inner>,
    id: &InstallationId,
    descriptor: &ResourceDescriptor,
    sandbox: &Sandbox,
    layout: &StagingLayout,
    step: &InstallStep,
    cancel: &CancellationToken,
    sink: &Arc<ProgressSink>,
) -> Result<(), InstallError> {
    if let Some(artifact) = skips_missing_optional_artifact(descriptor, sandbox, step).await {
        tracing::info!(
            installation_id = %id,
            resource_id = %descriptor.resource_id,
            artifact = %artifact,
            op = step.label(),
            "skipping a step on an optional artifact that was not downloaded"
        );
        return Ok(());
    }
    match step {
        InstallStep::Move { from, to } => {
            let from = sandbox.resolve(descriptor, from)?;
            let to = sandbox.resolve(descriptor, to)?;
            fsutil::move_path(&from, &to).await
        }
        InstallStep::Copy { from, to } => {
            let from = sandbox.resolve(descriptor, from)?;
            let to = sandbox.resolve(descriptor, to)?;
            fsutil::copy_path(&from, &to).await
        }
        InstallStep::Extract {
            archive: source,
            into,
            format,
            strip_components,
        } => {
            let source = sandbox.resolve(descriptor, source)?;
            let into = sandbox.resolve(descriptor, into)?;
            let sink = sink.clone();
            archive::extract(
                &source,
                &into,
                *format,
                *strip_components,
                cancel.clone(),
                Box::new(move |percent| sink.report(Some(percent), None)),
            )
            .await
        }
        InstallStep::CreateDirectory { path } => {
            let path = sandbox.resolve(descriptor, path)?;
            fsutil::create_dir_all(&path).await
        }
        InstallStep::Delete { path } => {
            let path = sandbox.resolve(descriptor, path)?;
            fsutil::remove_path(&path).await
        }
        InstallStep::VerifyFile {
            path,
            min_size,
            checksum,
        } => {
            let path = sandbox.resolve(descriptor, path)?;
            fsutil::verify_file(&path, *min_size, checksum.as_ref()).await
        }
        InstallStep::VerifyDirectory {
            path,
            required_entries,
        } => {
            let path = sandbox.resolve(descriptor, path)?;
            verify_directory(&path, required_entries).await
        }
        InstallStep::WriteFile { path, contents } => {
            let path = sandbox.resolve(descriptor, path)?;
            fsutil::ensure_parent(&path).await?;
            tokio::fs::write(&path, contents.as_bytes())
                .await
                .map_err(|e| InstallError::io(&format!("write {}", path.display()), &e))
        }
        InstallStep::Validate { validator, params } => {
            let implementation = inner.registry.validator(validator)?;
            inner
                .set_status(id, InstallationStatus::Validating, None)
                .await;
            let ctx = context(
                id,
                descriptor,
                layout,
                sandbox,
                params.clone(),
                cancel.clone(),
                sink,
            );
            let outcome = implementation.validate(&ctx).await;
            if let Err(err) = &outcome {
                tracing::error!(
                    installation_id = %id,
                    resource_id = %descriptor.resource_id,
                    validator = %validator,
                    error = %err,
                    "validation_failed"
                );
                return Err(InstallError::ValidationFailed(err.to_string()));
            }
            inner
                .set_status(id, InstallationStatus::Installing, None)
                .await;
            Ok(())
        }
    }
}

async fn verify_directory(path: &Path, required_entries: &[String]) -> Result<(), InstallError> {
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| InstallError::io(&format!("stat {}", path.display()), &e))?;
    if !meta.is_dir() {
        return Err(InstallError::Io(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    for entry in required_entries {
        let candidate = paths::resolve_within(path, entry)?;
        if !fsutil::exists(&candidate).await {
            return Err(InstallError::Io(format!(
                "{} is missing required entry '{entry}'",
                path.display()
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Adoption
// ---------------------------------------------------------------------------

/// The read-only subset of the plan `adopt()` runs against an *existing*
/// final target: structural checks only, no `Validate`, no mutation, and
/// steps referring to staging (artifacts, work) are skipped — there is no
/// staging for an adopted resource.
pub(crate) async fn run_adoption_step(
    index: usize,
    step: &InstallStep,
    target: &InstallTarget,
) -> Result<(), InstallError> {
    let resolve = |reference: &PathRef| -> Option<Result<PathBuf, InstallError>> {
        match reference {
            PathRef::Target { path } => Some(match target.kind {
                InstallTargetKind::File => {
                    if path.is_empty() {
                        Ok(target.path.clone())
                    } else {
                        Err(InstallError::InvalidDescriptor(format!(
                            "target is a file: PathRef::Target must use an empty path, got '{path}'"
                        )))
                    }
                }
                InstallTargetKind::Directory => paths::resolve_within(&target.path, path),
            }),
            PathRef::Artifact { .. } | PathRef::Work { .. } => None,
        }
    };
    let fail = |err: InstallError| InstallError::StepFailed {
        step: index,
        label: step.label().to_string(),
        message: err.to_string(),
    };

    match step {
        InstallStep::VerifyFile {
            path,
            min_size,
            checksum,
        } => {
            let Some(resolved) = resolve(path) else {
                return Ok(());
            };
            let resolved = resolved.map_err(fail)?;
            fsutil::verify_file(&resolved, *min_size, checksum.as_ref())
                .await
                .map_err(fail)
        }
        InstallStep::VerifyDirectory {
            path,
            required_entries,
        } => {
            let Some(resolved) = resolve(path) else {
                return Ok(());
            };
            let resolved = resolved.map_err(fail)?;
            verify_directory(&resolved, required_entries)
                .await
                .map_err(fail)
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArtifactDescriptor, InstallPlan, InstallTarget, InstallationStrategy};

    fn descriptor(kind: InstallTargetKind) -> ResourceDescriptor {
        ResourceDescriptor {
            resource_id: "r".into(),
            display_name: "R".into(),
            artifacts: vec![ArtifactDescriptor::new("bundle", "http://x/b.zip", "b.zip")],
            target: InstallTarget {
                path: PathBuf::from("/roots/thing"),
                kind,
            },
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::default(),
            },
            metadata: serde_json::Value::Null,
        }
    }

    fn sandbox(kind: InstallTargetKind) -> Sandbox {
        let layout =
            staging::layout(Path::new("/staging"), &InstallationId::from("i1")).expect("layout");
        Sandbox::new(&layout, &descriptor(kind).target).expect("sandbox")
    }

    #[test]
    fn artifact_refs_resolve_to_the_staged_file_name() {
        let d = descriptor(InstallTargetKind::File);
        let s = sandbox(InstallTargetKind::File);
        assert_eq!(
            s.resolve(&d, &PathRef::artifact("bundle"))
                .expect("resolve"),
            PathBuf::from("/staging/i1/artifacts/b.zip")
        );
        assert!(s.resolve(&d, &PathRef::artifact("nope")).is_err());
    }

    #[test]
    fn work_refs_resolve_inside_the_work_directory() {
        let d = descriptor(InstallTargetKind::File);
        let s = sandbox(InstallTargetKind::File);
        assert_eq!(
            s.resolve(&d, &PathRef::work("unpacked/x"))
                .expect("resolve"),
            PathBuf::from("/staging/i1/work/unpacked/x")
        );
        assert!(s.resolve(&d, &PathRef::work("../escape")).is_err());
    }

    #[test]
    fn a_file_target_is_the_commit_path_itself_and_refuses_a_sub_path() {
        let d = descriptor(InstallTargetKind::File);
        let s = sandbox(InstallTargetKind::File);
        assert_eq!(
            s.resolve(&d, &PathRef::target_root()).expect("resolve"),
            PathBuf::from("/staging/i1/commit/thing")
        );
        assert!(s.resolve(&d, &PathRef::target("inside")).is_err());
        assert!(validate_path_ref(&d, &PathRef::target("inside")).is_err());
        assert!(validate_path_ref(&d, &PathRef::target_root()).is_ok());
    }

    #[test]
    fn a_directory_target_resolves_sub_paths_under_the_commit_directory() {
        let d = descriptor(InstallTargetKind::Directory);
        let s = sandbox(InstallTargetKind::Directory);
        assert_eq!(
            s.resolve(&d, &PathRef::target_root()).expect("resolve"),
            PathBuf::from("/staging/i1/commit/thing")
        );
        assert_eq!(
            s.resolve(&d, &PathRef::target("voices/af.bin"))
                .expect("resolve"),
            PathBuf::from("/staging/i1/commit/thing/voices/af.bin")
        );
        assert!(s.resolve(&d, &PathRef::target("../../etc")).is_err());
        assert!(validate_path_ref(&d, &PathRef::target("voices/af.bin")).is_ok());
    }

    /// A directory symlink dropped into `work/` (by a custom installer, or by
    /// anything else with access to staging) must not make the *next* step
    /// resolve to a path outside the sandbox.
    #[cfg(unix)]
    #[test]
    fn a_directory_symlink_inside_the_sandbox_cannot_redirect_a_later_step() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).expect("outside");
        let layout = staging::layout(tmp.path(), &InstallationId::from("i1")).expect("layout");
        std::fs::create_dir_all(&layout.work).expect("work");
        std::fs::create_dir_all(&layout.commit).expect("commit");

        let d = descriptor(InstallTargetKind::File);
        let s = Sandbox::new(&layout, &d.target).expect("sandbox");

        // A plain nested path is fine…
        std::fs::create_dir_all(layout.work.join("unpacked")).expect("unpacked");
        assert!(s.resolve(&d, &PathRef::work("unpacked/x")).is_ok());

        // …the same shape through a symlink is not.
        std::os::unix::fs::symlink(&outside, layout.work.join("escape")).expect("symlink");
        assert!(matches!(
            s.resolve(&d, &PathRef::work("escape/x")),
            Err(InstallError::PathEscape(_))
        ));
        assert!(!outside.join("x").exists());
    }

    #[test]
    fn step_path_refs_lists_both_ends_of_a_transfer() {
        let step = InstallStep::Move {
            from: PathRef::artifact("bundle"),
            to: PathRef::target_root(),
        };
        assert_eq!(step_path_refs(&step).len(), 2);
        assert!(step_path_refs(&InstallStep::Validate {
            validator: "v".into(),
            params: serde_json::Value::Null
        })
        .is_empty());
    }
}
