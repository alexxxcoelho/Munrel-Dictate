// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! App classes shared by the capture engine and the recipes extractors, so the
//! two never disagree on what a "terminal" is.

/// Lowercase identifiers of terminal emulators: macOS bundle ids, Windows
/// executable names and the display names the window list reports.
const TERMINAL_APPS: [&str; 22] = [
    "com.apple.terminal",
    "com.googlecode.iterm2",
    "dev.warp.warp-stable",
    "com.mitchellh.ghostty",
    "windowsterminal.exe",
    "pwsh.exe",
    "powershell.exe",
    "cmd.exe",
    "wezterm-gui.exe",
    "org.alacritty",
    "net.kovidgoyal.kitty",
    "alacritty.exe",
    "kitty",
    "wezterm",
    "terminal",
    "iterm2",
    "ghostty",
    "warp",
    "alacritty",
    "windows terminal",
    "wezterm-gui",
    "windowsterminal",
];

/// `true` when `app` (a bundle id, executable name or display name, any case)
/// is a terminal emulator.
pub fn is_terminal_app(app: &str) -> bool {
    let a = app.trim().to_ascii_lowercase();
    TERMINAL_APPS.contains(&a.as_str()) || a.starts_with("dev.warp.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_bundle_ids_exes_and_display_names() {
        for app in [
            "com.apple.Terminal",
            "Terminal",
            "iTerm2",
            "com.mitchellh.ghostty",
            "Ghostty",
            "Warp",
            "dev.warp.Warp-Preview",
            "WezTerm",
            "wezterm-gui.exe",
            "Windows Terminal",
            "WindowsTerminal.exe",
        ] {
            assert!(is_terminal_app(app), "{app}");
        }
    }

    #[test]
    fn rejects_non_terminals() {
        for app in [
            "Safari",
            "com.microsoft.VSCode",
            "Code",
            "Finder",
            "",
            "Terminal Notes",
        ] {
            assert!(!is_terminal_app(app), "{app}");
        }
    }
}
