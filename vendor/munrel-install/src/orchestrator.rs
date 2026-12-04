// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The bridge between the download layer and the installation state machine.
//!
//! One background task consumes `DownloadManager::subscribe()` and routes
//! each event by the `download_id` *this* manager recorded when it queued the
//! transfer — never by the event's `metadata`, which is written for
//! diagnostics and can be claimed by anything else sharing the download
//! manager. It never interprets another component's downloads, and it never
//! blocks the download manager: a lagging subscription resynchronizes from
//! `DownloadManager::get()` instead of replaying lost events.

use std::sync::Arc;

use munrel_download::{DownloadEvent, DownloadRequest, DownloadStatus};
use tokio::sync::broadcast::error::RecvError;

use crate::manager::Inner;
use crate::{
    commit, fsutil, staging, ArtifactDownloadState, InstallError, Installation, InstallationError,
    InstallationId, InstallationStatus, InstalledResource,
};

/// Start the single download-event consumer. A manager built without a
/// download manager has nothing to consume.
pub(crate) fn start_event_loop(inner: &Arc<Inner>) {
    let Some(downloads) = inner.downloads.clone() else {
        return;
    };
    let mut events = downloads.subscribe();
    let consumer = inner.clone();
    let handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = consumer.shutdown.cancelled() => break,
                received = events.recv() => match received {
                    Ok(event) => on_download_event(&consumer, event).await,
                    Err(RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, "download events were dropped; resynchronizing");
                        resync_all(&consumer).await;
                    }
                    Err(RecvError::Closed) => break,
                },
            }
        }
    });
    inner.set_event_task(handle);
}

async fn on_download_event(inner: &Arc<Inner>, event: DownloadEvent) {
    let (installation_id, artifact_id, next) = match &event {
        DownloadEvent::Completed { id, .. } => {
            let Some((installation_id, artifact_id)) = locate(inner, id) else {
                return;
            };
            (installation_id, artifact_id, ArtifactDownloadState::Ready)
        }
        DownloadEvent::Failed { id, error } => {
            let Some((installation_id, artifact_id)) = locate(inner, id) else {
                return;
            };
            (
                installation_id,
                artifact_id,
                ArtifactDownloadState::Failed {
                    message: error.to_string(),
                },
            )
        }
        DownloadEvent::Cancelled { id } => {
            let Some((installation_id, artifact_id)) = locate(inner, id) else {
                return;
            };
            (
                installation_id,
                artifact_id,
                ArtifactDownloadState::Failed {
                    message: "the download was cancelled".into(),
                },
            )
        }
        DownloadEvent::Started { id } => {
            let Some((installation_id, artifact_id)) = locate(inner, id) else {
                return;
            };
            (
                installation_id,
                artifact_id,
                ArtifactDownloadState::Downloading,
            )
        }
        _ => return,
    };

    if inner
        .installation(&installation_id)
        .is_none_or(|i| i.status.is_terminal())
    {
        return;
    }
    inner.set_artifact_state(&installation_id, &artifact_id, next);
    advance(inner, &installation_id).await;
}

/// Which (installation, artifact) an event is about.
///
/// **Only** the `download_id` this manager recorded in
/// [`ArtifactDownload::download_id`](crate::ArtifactDownload) when it queued
/// the transfer. The event's `metadata` is written by us for diagnostics, but
/// it travels through the download manager's persisted state and is echoed
/// back verbatim on every event of a job — routing on it would let any other
/// component (or an edited `state.json`) name one of our installations and
/// mark its artifacts `Ready`. The recorded id is a fact of *our* state file
/// and cannot be claimed from outside.
fn locate(
    inner: &Arc<Inner>,
    download_id: &munrel_download::DownloadId,
) -> Option<(InstallationId, String)> {
    let state = inner.state();
    state.installations.iter().find_map(|installation| {
        installation
            .downloads
            .iter()
            .find(|d| d.download_id.as_ref() == Some(download_id))
            .map(|d| (installation.id.clone(), d.artifact_id.clone()))
    })
}

/// Re-evaluate an installation waiting on its downloads: fail it, stage it,
/// or keep waiting.
pub(crate) async fn advance(inner: &Arc<Inner>, id: &InstallationId) {
    let Some(installation) = inner.installation(id) else {
        return;
    };
    if !matches!(
        installation.status,
        InstallationStatus::Planning | InstallationStatus::WaitingForDownloads
    ) {
        return;
    }

    // Every artifact — optional ones included — must have *settled* before
    // the plan runs. An optional artifact still downloading is not "absent":
    // staging while it is in flight would run the plan against a file the
    // download manager is about to write, and the step that skips it would be
    // deciding on a race.
    let mut all_settled = true;
    let mut failure: Option<(String, String)> = None;
    for artifact in &installation.descriptor.artifacts {
        let state = installation
            .downloads
            .iter()
            .find(|d| d.artifact_id == artifact.id)
            .map(|d| d.state.clone());
        match state {
            Some(ArtifactDownloadState::Ready) => {}
            Some(ArtifactDownloadState::Failed { message }) => {
                if artifact.required && failure.is_none() {
                    failure = Some((artifact.id.clone(), message));
                }
            }
            _ => all_settled = false,
        }
    }

    if let Some((artifact, message)) = failure {
        if !inner.claim_terminal_from_downloads(id) {
            return;
        }
        cancel_downloads(inner, &installation).await;
        let error = InstallError::DownloadFailed {
            artifact: artifact.clone(),
            message,
        };
        tracing::error!(
            installation_id = %id,
            resource_id = %installation.resource_id(),
            artifact = %artifact,
            error = %error,
            "a required artifact could not be downloaded"
        );
        inner
            .set_status(
                id,
                InstallationStatus::Failed,
                Some(InstallationError {
                    stage: InstallationStatus::WaitingForDownloads,
                    message: error.to_string(),
                    retryable_from_staging: false,
                }),
            )
            .await;
        return;
    }

    if !all_settled {
        return;
    }

    // The Staged boundary is where "the download layer says Ready" becomes
    // "the executor may read these bytes". `Ready` is a status; what the plan
    // is about to consume is a *file*, and between the two lies a completed
    // download whose destination anything could have touched. Re-check every
    // required artifact against its declared size and checksum before a step
    // ever opens it.
    if let Some((artifact, message)) = staged_artifacts_are_invalid(inner, id, &installation).await
    {
        if !inner.claim_terminal_from_downloads(id) {
            return;
        }
        cancel_downloads(inner, &installation).await;
        tracing::error!(
            installation_id = %id,
            resource_id = %installation.resource_id(),
            artifact = %artifact,
            error = %message,
            "a downloaded artifact does not match its descriptor; refusing to install it"
        );
        inner
            .set_status(
                id,
                InstallationStatus::Failed,
                Some(InstallationError {
                    stage: InstallationStatus::Staged,
                    message: format!(
                        "artifact '{artifact}' failed verification before installing: {message}"
                    ),
                    // Whatever is in staging is exactly what failed the check:
                    // re-running from it would fail the same way.
                    retryable_from_staging: false,
                }),
            )
            .await;
        return;
    }

    // The executor slot is taken *before* `Staged` is announced (which
    // persists and fsyncs): a `cancel()` landing in that window then cancels
    // a token the executor observes, instead of finding no task, stamping
    // `Cancelled`, and watching the installation proceed anyway.
    let Ok((token, generation)) = inner.reserve_executor(id) else {
        return;
    };
    if !inner.claim_staged(id) {
        inner.release_reservation(id, generation);
        return;
    }
    tracing::info!(
        installation_id = %id,
        resource_id = %installation.resource_id(),
        "staged"
    );
    inner.set_status(id, InstallationStatus::Staged, None).await;
    inner.spawn_reserved(id.clone(), token, generation);
}

/// `Some((artifact_id, message))` for the first *required* artifact that is
/// not on disk exactly as the descriptor declares it. The same verification
/// `retry` runs, applied one step earlier.
async fn staged_artifacts_are_invalid(
    inner: &Arc<Inner>,
    id: &InstallationId,
    installation: &Installation,
) -> Option<(String, String)> {
    let layout = match inner.layout(id) {
        Ok(layout) => layout,
        Err(err) => return Some(("<staging>".to_string(), err.to_string())),
    };
    for artifact in installation
        .descriptor
        .artifacts
        .iter()
        .filter(|a| a.required)
    {
        let path = match staging::artifact_path(&layout, &artifact.file_name) {
            Ok(path) => path,
            Err(err) => return Some((artifact.id.clone(), err.to_string())),
        };
        // Exact size and checksum: `verify_artifact`, not `verify_file`,
        // whose size is a lower bound for plan steps.
        if let Err(err) =
            fsutil::verify_artifact(&path, artifact.expected_size, artifact.checksum.as_ref()).await
        {
            return Some((artifact.id.clone(), err.to_string()));
        }
    }
    None
}

/// Queue one download per artifact (or only the listed ones, for `retry`).
pub(crate) async fn queue_downloads(
    inner: &Arc<Inner>,
    id: &InstallationId,
    only: Option<&[String]>,
) -> Result<(), InstallError> {
    let downloads = inner.downloads.as_ref().ok_or_else(|| {
        InstallError::InvalidDescriptor("this manager was built without a download manager".into())
    })?;
    let installation = inner
        .installation(id)
        .ok_or_else(|| InstallError::NotFound(id.clone()))?;
    let layout = inner.layout(id)?;
    let descriptor = &installation.descriptor;
    let multiple = descriptor.artifacts.len() > 1;

    for artifact in &descriptor.artifacts {
        if only.is_some_and(|wanted| !wanted.iter().any(|w| w == &artifact.id)) {
            continue;
        }
        let destination = staging::artifact_path(&layout, &artifact.file_name)?;
        let display_name = if multiple {
            format!("{} · {}", descriptor.display_name, artifact.file_name)
        } else {
            descriptor.display_name.clone()
        };
        let mut request = DownloadRequest::new(artifact.url.clone(), destination)
            .with_display_name(display_name.clone())
            .with_metadata(serde_json::json!({
                "installationId": id.as_str(),
                "artifactId": artifact.id,
                "resourceId": descriptor.resource_id,
                "displayName": display_name,
            }));
        if let Some(size) = artifact.expected_size {
            request = request.with_expected_size(size);
        }
        if let Some(checksum) = &artifact.checksum {
            request = request.with_checksum(checksum.clone());
        }

        match downloads.queue(request).await {
            Ok(download_id) => {
                let mut state = inner.state();
                if let Some(installation) = state.installation_mut(id) {
                    if let Some(entry) = installation
                        .downloads
                        .iter_mut()
                        .find(|d| d.artifact_id == artifact.id)
                    {
                        entry.download_id = Some(download_id);
                        entry.state = ArtifactDownloadState::Pending;
                    }
                }
            }
            Err(err) => {
                tracing::error!(
                    installation_id = %id,
                    artifact = %artifact.id,
                    error = %err,
                    "could not queue the artifact download"
                );
                inner.set_artifact_state(
                    id,
                    &artifact.id,
                    ArtifactDownloadState::Failed {
                        message: err.to_string(),
                    },
                );
            }
        }
    }
    inner.persist().await;
    Ok(())
}

/// Cancel every still-running download of an installation.
pub(crate) async fn cancel_downloads(inner: &Arc<Inner>, installation: &Installation) {
    let Some(downloads) = inner.downloads.as_ref() else {
        return;
    };
    for entry in &installation.downloads {
        let Some(download_id) = &entry.download_id else {
            continue;
        };
        let running = downloads
            .get(download_id)
            .is_some_and(|item| !item.status.is_terminal());
        if running {
            if let Err(err) = downloads.cancel(download_id).await {
                tracing::debug!(download_id = %download_id, error = %err, "could not cancel the download");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Recovery
// ---------------------------------------------------------------------------

/// Bring every non-terminal installation back to a running state after a
/// restart (or a crash).
pub(crate) async fn recover(inner: &Arc<Inner>) {
    drop_registry_entries_outside_the_roots(inner).await;

    let pending: Vec<Installation> = inner
        .state()
        .installations
        .iter()
        .filter(|i| !i.status.is_terminal())
        .cloned()
        .collect();

    for installation in pending {
        let id = installation.id.clone();
        match installation.status {
            InstallationStatus::RollingBack => {
                // The descriptor comes back from `installations.json`, so the
                // paths a rollback is about to move are re-validated against
                // the manager's roots before anything is restored.
                let target = installation.descriptor.target.path.clone();
                let aside = commit::aside_path(&target, &id);
                let allowed = commit::ensure_target_allowed(&target, &inner.installation_roots)
                    .and_then(|()| match &aside {
                        Some(aside) => {
                            commit::ensure_target_allowed(aside, &inner.installation_roots)
                        }
                        None => Ok(()),
                    });
                match (allowed, aside) {
                    (Ok(()), Some(aside)) => commit::restore(&aside, &target).await,
                    (Ok(()), None) => {}
                    (Err(err), _) => tracing::error!(
                        installation_id = %id,
                        path = %target.display(),
                        error = %err,
                        "refusing to restore a target outside every installation root"
                    ),
                }
                tracing::warn!(installation_id = %id, "finishing an interrupted rollback");
                inner
                    .set_status(
                        &id,
                        InstallationStatus::Failed,
                        Some(InstallationError {
                            stage: InstallationStatus::RollingBack,
                            message: "the process stopped during the commit; the previous target was restored".into(),
                            retryable_from_staging: true,
                        }),
                    )
                    .await;
            }
            InstallationStatus::Staged
            | InstallationStatus::Installing
            | InstallationStatus::Validating => {
                // The commit is two renames — target aside, then new target
                // into place — and the process may have died between them.
                // Settle that *before* an executor runs again, or the aside
                // copy is either lost (the retry's own aside overwrites it)
                // or left behind for ever.
                settle_interrupted_commit(inner, &installation).await;
                // Steps are idempotent because `work/` and `commit/` are
                // rebuilt from the artifacts on every run.
                tracing::info!(installation_id = %id, from = %installation.status, "resuming from staging");
                if let Ok((token, generation)) = inner.reserve_executor(&id) {
                    inner
                        .set_status(&id, InstallationStatus::Staged, None)
                        .await;
                    inner.spawn_reserved(id, token, generation);
                }
            }
            InstallationStatus::Planning | InstallationStatus::WaitingForDownloads => {
                resync(inner, &id).await;
            }
            InstallationStatus::Installed
            | InstallationStatus::Failed
            | InstallationStatus::Cancelled => {}
        }
    }
}

/// Repair a commit the process died in the middle of.
///
/// `commit()` moves an existing target to `<target>.replaced-<id>` and only
/// then renames the new tree onto the target. A crash between the two leaves
/// the aside copy as the *only* copy; a crash just after leaves it as a
/// duplicate. Both are settled here, before anything else touches the target:
///
/// * aside present, target absent → the previous target is restored;
/// * aside present, target present → the aside copy is stale, and deleted.
async fn settle_interrupted_commit(inner: &Arc<Inner>, installation: &Installation) {
    let id = &installation.id;
    let target = installation.descriptor.target.path.clone();
    let Some(aside) = commit::aside_path(&target, id) else {
        return;
    };
    if !fsutil::exists(&aside).await {
        return;
    }
    if let Err(err) = commit::ensure_target_allowed(&target, &inner.installation_roots)
        .and_then(|()| commit::ensure_target_allowed(&aside, &inner.installation_roots))
    {
        tracing::error!(
            installation_id = %id,
            path = %target.display(),
            error = %err,
            "refusing to touch an aside copy outside every installation root"
        );
        return;
    }
    if fsutil::exists(&target).await {
        tracing::warn!(
            installation_id = %id,
            path = %aside.display(),
            "dropping the copy left aside by an interrupted commit; the target is in place"
        );
        if let Err(err) = fsutil::remove_path(&aside).await {
            tracing::warn!(installation_id = %id, error = %err, "could not delete the aside copy");
        }
    } else {
        tracing::warn!(
            installation_id = %id,
            path = %target.display(),
            "restoring the target an interrupted commit had moved aside"
        );
        commit::restore(&aside, &target).await;
    }
}

/// `installations.json` is only a file: an entry whose target no longer sits
/// inside an installation root is data this manager must not act on — a later
/// `remove_resource` would delete it, a later `adopt` would trust it. Drop it
/// loudly instead.
async fn drop_registry_entries_outside_the_roots(inner: &Arc<Inner>) {
    let doomed: Vec<InstalledResource> = {
        let state = inner.state();
        state
            .installed
            .iter()
            .filter(|resource| {
                commit::ensure_target_allowed(&resource.target.path, &inner.installation_roots)
                    .is_err()
            })
            .cloned()
            .collect()
    };
    if doomed.is_empty() {
        return;
    }
    for resource in &doomed {
        tracing::error!(
            resource_id = %resource.resource_id,
            path = %resource.target.path.display(),
            "dropping a registry entry whose target is outside every installation root"
        );
    }
    {
        let mut state = inner.state();
        state
            .installed
            .retain(|resource| !doomed.iter().any(|d| d.resource_id == resource.resource_id));
    }
    inner.persist().await;
    for resource in doomed {
        inner.emit(crate::InstallationEvent::ResourceRemoved {
            resource_id: resource.resource_id,
        });
    }
}

async fn resync_all(inner: &Arc<Inner>) {
    let waiting: Vec<InstallationId> = inner
        .state()
        .installations
        .iter()
        .filter(|i| {
            matches!(
                i.status,
                InstallationStatus::Planning | InstallationStatus::WaitingForDownloads
            )
        })
        .map(|i| i.id.clone())
        .collect();
    for id in waiting {
        resync(inner, &id).await;
    }
}

/// Re-derive every artifact state from the download manager and from what is
/// actually on disk, re-queue what is gone, then advance.
async fn resync(inner: &Arc<Inner>, id: &InstallationId) {
    let Some(installation) = inner.installation(id) else {
        return;
    };
    let Ok(layout) = inner.layout(id) else {
        return;
    };
    if staging::create(&layout).await.is_err() {
        return;
    }

    let mut to_queue: Vec<String> = Vec::new();
    for artifact in &installation.descriptor.artifacts {
        let staged = match staging::artifact_path(&layout, &artifact.file_name) {
            Ok(path) => staged_looks_complete(&path, artifact.expected_size).await,
            Err(_) => false,
        };
        let item = installation
            .downloads
            .iter()
            .find(|d| d.artifact_id == artifact.id)
            .and_then(|d| d.download_id.as_ref())
            .and_then(|download_id| {
                inner
                    .downloads
                    .as_ref()
                    .and_then(|manager| manager.get(download_id))
            });

        let next = match item.as_ref().map(|i| i.status) {
            Some(DownloadStatus::Completed) if staged => ArtifactDownloadState::Ready,
            // Completed, but the file is not in staging any more (swept,
            // deleted, or never landed). Without this arm the installation
            // was parked in `Downloading` for ever, waiting on a job that
            // will never emit another event.
            Some(DownloadStatus::Completed) => {
                tracing::warn!(
                    installation_id = %id,
                    artifact = %artifact.id,
                    "the download completed but its file is missing from staging; re-queuing"
                );
                to_queue.push(artifact.id.clone());
                ArtifactDownloadState::Pending
            }
            Some(DownloadStatus::Failed) => ArtifactDownloadState::Failed {
                message: item
                    .as_ref()
                    .and_then(|i| i.last_error.as_ref())
                    .map_or_else(|| "the download failed".to_string(), |e| e.to_string()),
            },
            Some(DownloadStatus::Cancelled) => ArtifactDownloadState::Failed {
                message: "the download was cancelled".into(),
            },
            Some(_) => ArtifactDownloadState::Downloading,
            None if staged => ArtifactDownloadState::Ready,
            _ => {
                to_queue.push(artifact.id.clone());
                ArtifactDownloadState::Pending
            }
        };
        inner.set_artifact_state(id, &artifact.id, next);
    }

    if !to_queue.is_empty() && inner.downloads.is_some() {
        tracing::info!(installation_id = %id, artifacts = ?to_queue, "re-queuing downloads after a restart");
        if let Err(err) = queue_downloads(inner, id, Some(&to_queue)).await {
            tracing::error!(installation_id = %id, error = %err, "could not re-queue downloads");
        }
    }
    advance(inner, id).await;
}

/// Cheap staging check used on recovery: presence, and size when announced.
/// The full checksum is re-verified by `retry`, not on every start — hashing
/// multi-gigabyte artifacts at boot would be worse than a rare re-download.
async fn staged_looks_complete(path: &std::path::Path, expected_size: Option<u64>) -> bool {
    match fsutil::file_size(path).await {
        Ok(size) => expected_size.is_none_or(|expected| size == expected),
        Err(_) => false,
    }
}
