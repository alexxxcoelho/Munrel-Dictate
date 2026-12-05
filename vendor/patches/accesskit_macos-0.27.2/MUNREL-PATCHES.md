# accesskit_macos 0.27.2: local patch, reentrant AX queries

**Why:** Slint's accessibility on macOS goes through this crate. The adapter's
state is a `RefCell`, borrowed in two places:

- by each AX entry point (`accessibilityChildren`, `accessibilityFocusedUIElement`,
  `accessibilityHitTest`), while it builds the tree through Slint;
- by `update_if_active` / `update_view_focus_state`, when Slint pushes a change.

Two crashes were seen on 2026-12-05:

- On the main thread, « RefCell already borrowed » at `subclass.rs:305`
  (`update_if_active`). The app then aborted while tearing down.
- In `focus`, on a background thread, « RefCell already borrowed » followed by
  « panic in a function that cannot unwind ».

The cause is outside this crate. Munrel's own screen-capture thread
(`screenpipe-accessibility`) asked macOS for the focused app or element while
Munrel was frontmost. macOS answers such an in-process query **on the calling
thread**, so the adapter ran on two threads at once. That is fixed at the
source: the capture code no longer queries the host process. See
`host_is_frontmost` in `libs/screenpipe-accessibility/src/platform/macos.rs`,
and `focused_element_secure` in munrel-host-capabilities.

This patch stays as a safety net: a missed query becomes a skipped update, not
an abort.

**What:** the five `borrow_mut()` calls become `try_borrow_mut()`. Every edit is
marked `MUNREL PATCH`.

- If the state is already borrowed, an update is skipped. The next update
  carries the current tree.
- An AX query in the same situation answers like the plain `NSView` would.

**Second crash, same day:** « RefCell already borrowed » at `adapter.rs:167`
(`update_view_focus_state`, from `window_did_become_key`). This is the inner
`context.tree` RefCell, not the adapter state above. A window became key while
the tree was still borrowed, and the panic then aborted the app. The two
`context.tree.borrow_mut()` calls in `src/adapter.rs` (`update_if_active` and
`update_view_focus_state`) are now `try_borrow_mut()`, and the update is skipped
when the tree is busy.

**Wired in** the root `Cargo.toml` `[patch.crates-io]`. The version must match
the one in `Cargo.lock` (0.27.2, pulled by `accesskit_winit` through Slint).

**Upgrading:** copy the new version from the registry and reapply the 5 edits in
`src/subclass.rs` and the 2 in `src/adapter.rs`. Drop the patch once upstream handles reentrancy.
