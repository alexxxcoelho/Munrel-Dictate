// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! AI presets, one store for every Munrel app: the same `modes.json` of the
//! signed-in account is listed, edited and run by each of them.

pub mod app_pattern;
pub mod ask;
pub mod catalog;
pub mod emoji;
pub mod list;
pub mod render;
pub mod store;

pub use list::{list_presets, PresetEntry};
pub use store::*;
