// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Pure, testable core of Munrel Dictate: where files live, the settings and
//! session formats, the history list rows and the import of the old history
//! file, the bundled model, the advanced-import validators, the (opt-in) analytics payload and
//! the promotional-banner cadence.
//!
//! Nothing here touches Slint, the network or a database: the backend module
//! wires these rules to the real engine crates, and every decision it can get
//! wrong is a unit test in this module.

pub mod advanced;
pub mod analytics;
pub mod default_model;
pub mod history;
pub mod imports;
pub mod messages;
pub mod notices;
pub mod paths;
pub mod settings;
pub mod take;
pub mod updates;
pub mod upsell;
