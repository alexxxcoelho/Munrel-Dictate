// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

// Release builds on Windows are GUI-subsystem: no console window at launch.
// Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() -> Result<(), slint::PlatformError> {
    munrel_dictate_app::run()
}
