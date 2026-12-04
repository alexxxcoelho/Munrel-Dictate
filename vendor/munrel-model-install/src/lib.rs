// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! # munrel-model-install
//!
//! The model layer's installation half: it turns a gateway catalog row into a
//! [`ModelDescriptor`], drives it through `munrel-install`, and projects the
//! result into the [`ModelState`](munrel_models::ModelState) a UI row renders.
//!
//! ```ignore
//! service.replace_catalog(ModelKind::Stt, from_catalog_rows(&rows, &roots, Platform::current()));
//! service.install_model("whisper-large-v3").await?;
//! ```
//!
//! Those two lines replace per-kind download commands, per-kind progress event
//! shapes, parallel copies of the downloader, several answers to "is it
//! installed?", and a `match family` in every caller. What a model needs to
//! land on disk is *data in its descriptor* — artifacts, target, plan — and
//! one code path executes all of them.
//!
//! ## Layers
//!
//! ```text
//! munrel-download        bytes, .part files, checksums, retries
//! munrel-install         staging, plans, targets, transactional commit
//! munrel-models          ModelDescriptor, ModelState (vocabulary only)
//! munrel-model-install   catalog row → descriptor, ModelService, Tauri commands  ← you are here
//! host application       registers commands, wires validators, owns the runtime
//! ```
//!
//! ## What the app still has to do
//!
//! - Convert its catalog rows into [`CatalogRow`](munrel_models::CatalogRow)
//!   and feed [`descriptor::from_catalog_rows`].
//! - Register [`builtin::defaults`] with `ModelService::upsert_descriptor`.
//! - Call [`ModelService::adopt_all_present`] once at startup so models
//!   already on disk are not downloaded again.
//! - Report load state with `ModelService::set_runtime_status` — this crate
//!   never loads a model.

pub mod builtin;
pub mod catalog_sync;
pub mod descriptor;
pub mod embedding;
pub mod error;
pub mod families;
pub mod legacy;
pub mod licence_consent;
pub mod peer;
pub mod pinned;
mod pocket;
pub mod reveal;
pub mod roots;
pub mod scribe;
pub mod service;

#[cfg(feature = "tauri")]
pub mod tauri_commands;

#[cfg(feature = "gateway")]
pub mod gateway_catalog;

pub use munrel_download;
pub use munrel_install;
pub use munrel_models;

pub use descriptor::{
    companion_descriptor_coreml, derive_coreml_url_from_ggml, from_catalog_row, from_catalog_rows,
};
pub use error::ModelError;
pub use legacy::legacy_presence;
pub use reveal::{download_reveal_target, reveal};
pub use roots::{ModelRoots, Platform};
pub use service::{project_state, ModelEvent, ModelRegistry, ModelService, ModelServiceBuilder};

/// Fixtures shared by the unit tests of several modules.
#[cfg(test)]
pub(crate) mod tests_support {
    use munrel_models::CatalogRow;

    /// A minimal catalog row: the four fields every rule reads.
    pub fn row(id: &str, name: &str, family: &str, download_url: &str) -> CatalogRow {
        CatalogRow {
            id: id.to_string(),
            name: name.to_string(),
            family: Some(family.to_string()),
            download_url: Some(download_url.to_string()),
            ..CatalogRow::default()
        }
    }
}
