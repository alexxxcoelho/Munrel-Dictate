// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The onboarding steps the window knows, and an app's ordered flow.
//!
//! The window (`ui/windows/onboarding.slint`) holds one entry per known step
//! (title, picture, body), indexed by [`StepId::kind`]. An app picks its steps
//! and their order with a [`Flow`] and pushes [`Flow::kinds`] into the
//! window's `flow` property; the window walks that list (Back / Skip /
//! Continue) and reports the step on screen in `current-kind`.

/// A step of the onboarding window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepId {
    /// What the app is, what stays on the computer.
    Welcome,
    /// Interface and dictation languages.
    Language,
    /// The dictation shortcut.
    Hotkey,
    /// Microphone permission (and the host's secret store check).
    Permissions,
    /// Accessibility permission (paste into the active app).
    Accessibility,
    /// Microphone choice and test.
    Microphone,
    /// The speech-to-text model.
    Model,
    /// Local text clean-up languages.
    Cleanup,
    /// Transcription context and automatic copy / paste.
    Context,
    /// Speech synthesis.
    Speech,
    /// The answering model of the host app.
    Assistant,
    /// Anonymous usage statistics.
    Analytics,
    /// The last step: the shortcut to remember.
    Ready,
    /// Sign in or create an account: the sign-in window's form. The host
    /// says whether it is required (`OnboardingConfig.account-required`: no
    /// « Passer », the onboarding cannot end without an account).
    Account,
}

impl StepId {
    /// Every known step, in the window's table order.
    pub const ALL: [StepId; 14] = [
        StepId::Welcome,
        StepId::Language,
        StepId::Hotkey,
        StepId::Permissions,
        StepId::Accessibility,
        StepId::Microphone,
        StepId::Model,
        StepId::Cleanup,
        StepId::Context,
        StepId::Speech,
        StepId::Assistant,
        StepId::Analytics,
        StepId::Ready,
        StepId::Account,
    ];

    /// Index of the step in the window's table (`flow` values, `current-kind`).
    pub fn kind(self) -> i32 {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0) as i32
    }

    /// The step at a window table index.
    pub fn from_kind(kind: i32) -> Option<StepId> {
        usize::try_from(kind)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
    }

    /// Stable name (stored progress, logs).
    pub fn slug(self) -> &'static str {
        match self {
            StepId::Welcome => "welcome",
            StepId::Language => "language",
            StepId::Hotkey => "hotkey",
            StepId::Permissions => "permissions",
            StepId::Accessibility => "accessibility",
            StepId::Microphone => "microphone",
            StepId::Model => "model",
            StepId::Cleanup => "cleanup",
            StepId::Context => "context",
            StepId::Speech => "speech",
            StepId::Assistant => "assistant",
            StepId::Analytics => "analytics",
            StepId::Ready => "ready",
            StepId::Account => "account",
        }
    }

    pub fn from_slug(slug: &str) -> Option<StepId> {
        Self::ALL.into_iter().find(|s| s.slug() == slug.trim())
    }

    /// The window draws this step (an entry and a body exist).
    pub fn has_body(self) -> bool {
        true
    }

    /// The window always offers « Passer » on this step (the account step
    /// offers it only when the host does not require an account).
    pub fn skippable(self) -> bool {
        matches!(self, StepId::Assistant)
    }

    /// While this step shows, the host re-checks the permissions every second.
    pub fn polls_permissions(self) -> bool {
        matches!(
            self,
            StepId::Permissions | StepId::Accessibility | StepId::Microphone
        )
    }
}

/// Why a list of steps cannot be a flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowError {
    Empty,
    Duplicate(StepId),
    /// The window cannot draw this step yet.
    NoBody(StepId),
    /// The last step finishes the onboarding: it must be [`StepId::Ready`].
    MustEndWithReady,
}

/// An app's ordered onboarding steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flow {
    steps: Vec<StepId>,
}

impl Flow {
    pub fn new(steps: &[StepId]) -> Result<Flow, FlowError> {
        if steps.is_empty() {
            return Err(FlowError::Empty);
        }
        for (i, step) in steps.iter().enumerate() {
            if steps[..i].contains(step) {
                return Err(FlowError::Duplicate(*step));
            }
            if !step.has_body() {
                return Err(FlowError::NoBody(*step));
            }
        }
        if steps.last() != Some(&StepId::Ready) {
            return Err(FlowError::MustEndWithReady);
        }
        Ok(Flow {
            steps: steps.to_vec(),
        })
    }

    pub fn steps(&self) -> &[StepId] {
        &self.steps
    }

    pub fn len(&self) -> usize {
        self.steps.len()
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    /// The window's `flow` property.
    pub fn kinds(&self) -> Vec<i32> {
        self.steps.iter().map(|s| s.kind()).collect()
    }

    /// The step at `position`, clamped to the flow.
    pub fn at(&self, position: usize) -> StepId {
        self.steps[position.min(self.steps.len() - 1)]
    }

    pub fn position(&self, step: StepId) -> Option<usize> {
        self.steps.iter().position(|s| *s == step)
    }

    pub fn is_last(&self, position: usize) -> bool {
        position + 1 >= self.steps.len()
    }

    /// Continue (or Skip, on a skippable step): the next position, clamped.
    pub fn next(&self, position: usize) -> usize {
        (position + 1).min(self.steps.len() - 1)
    }

    /// Back: the previous position, clamped.
    pub fn back(&self, position: usize) -> usize {
        position.saturating_sub(1).min(self.steps.len() - 1)
    }

    /// Skip from `position` when its step is skippable; `None` otherwise.
    pub fn skip(&self, position: usize) -> Option<usize> {
        self.at(position).skippable().then(|| self.next(position))
    }

    /// Where to reopen after an interruption: the stored step when this flow
    /// has it, else the first step this flow has after it in `previous`
    /// (another flow's order), else the start.
    pub fn resume(&self, stored: Option<&str>, previous: &[StepId]) -> usize {
        let Some(step) = stored.and_then(StepId::from_slug) else {
            return 0;
        };
        if let Some(p) = self.position(step) {
            return p;
        }
        let after = previous
            .iter()
            .position(|s| *s == step)
            .map_or(&[][..], |i| &previous[i + 1..]);
        after.iter().find_map(|s| self.position(*s)).unwrap_or(0)
    }

    /// Whether the host should poll the permissions at this window kind.
    pub fn polls_at_kind(kind: i32) -> bool {
        StepId::from_kind(kind).is_some_and(StepId::polls_permissions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use StepId::*;

    const FULL: [StepId; 13] = [
        Welcome,
        Language,
        Hotkey,
        Permissions,
        Accessibility,
        Microphone,
        Model,
        Cleanup,
        Context,
        Speech,
        Assistant,
        Analytics,
        Ready,
    ];

    #[test]
    fn kinds_follow_the_window_table() {
        let flow = Flow::new(&FULL).unwrap();
        assert_eq!(flow.kinds(), (0..13).collect::<Vec<i32>>());
        for step in StepId::ALL {
            assert_eq!(StepId::from_kind(step.kind()), Some(step));
            assert_eq!(StepId::from_slug(step.slug()), Some(step));
        }
        assert_eq!(StepId::from_kind(-1), None);
        assert_eq!(StepId::from_kind(99), None);
    }

    #[test]
    fn a_short_flow_keeps_its_order() {
        let flow = Flow::new(&[Welcome, Microphone, Accessibility, Hotkey, Model, Ready]).unwrap();
        assert_eq!(flow.kinds(), vec![0, 5, 4, 2, 6, 12]);
        assert_eq!(flow.at(1), Microphone);
        assert_eq!(flow.next(1), 2);
        assert_eq!(flow.back(1), 0);
        assert_eq!(flow.back(0), 0);
        assert_eq!(flow.next(5), 5);
        assert!(flow.is_last(5));
        assert!(!flow.is_last(4));
        assert_eq!(flow.at(42), Ready);
    }

    #[test]
    fn invalid_flows_are_refused() {
        assert_eq!(Flow::new(&[]), Err(FlowError::Empty));
        assert_eq!(
            Flow::new(&[Welcome, Welcome, Ready]),
            Err(FlowError::Duplicate(Welcome))
        );
        assert_eq!(
            Flow::new(&[Welcome, Model]),
            Err(FlowError::MustEndWithReady)
        );
    }

    #[test]
    fn only_skippable_steps_can_be_skipped() {
        let flow = Flow::new(&FULL).unwrap();
        let assistant = flow.position(Assistant).unwrap();
        assert_eq!(flow.skip(assistant), Some(assistant + 1));
        assert_eq!(flow.skip(flow.position(Model).unwrap()), None);
    }

    #[test]
    fn resume_reopens_on_the_stored_step_or_the_next_one_known() {
        let full = Flow::new(&FULL).unwrap();
        let short = Flow::new(&[Welcome, Microphone, Hotkey, Ready]).unwrap();
        assert_eq!(full.resume(Some("model"), &[]), 6);
        assert_eq!(short.resume(Some("microphone"), &FULL), 1);
        // Not in the short flow: the next step of the full order it has.
        assert_eq!(short.resume(Some("accessibility"), &FULL), 1);
        assert_eq!(short.resume(Some("analytics"), &FULL), 3);
        assert_eq!(short.resume(Some("nonsense"), &FULL), 0);
        assert_eq!(short.resume(None, &FULL), 0);
    }

    #[test]
    fn the_account_step_is_drawn_and_never_skipped_by_the_flow() {
        let flow = Flow::new(&[
            Welcome,
            Account,
            Permissions,
            Microphone,
            Accessibility,
            Hotkey,
            Model,
            Ready,
        ])
        .unwrap();
        assert_eq!(flow.at(1), Account);
        assert_eq!(flow.skip(1), None);
        assert_eq!(flow.kinds()[1], 13);
        // Reopened after a quit on the account step: it comes back there.
        assert_eq!(flow.resume(Some("account"), &[]), 1);
    }

    #[test]
    fn permission_steps_poll() {
        assert!(Flow::polls_at_kind(Permissions.kind()));
        assert!(Flow::polls_at_kind(Microphone.kind()));
        assert!(!Flow::polls_at_kind(Model.kind()));
        assert!(!Flow::polls_at_kind(-3));
    }

    /// The window's table and this enum agree: one entry per drawn step, in
    /// order, and the same skippable steps.
    #[test]
    fn the_window_table_matches_the_known_steps() {
        let slint = include_str!("../ui/windows/onboarding.slint");
        let table = slint
            .split("property <[OnboardingStep]> steps: [")
            .nth(1)
            .unwrap();
        let table = &table[..table.find("];").unwrap()];
        let entries: Vec<&str> = table
            .lines()
            .filter(|l| l.trim_start().starts_with("{ title:"))
            .collect();
        let drawn: Vec<StepId> = StepId::ALL.into_iter().filter(|s| s.has_body()).collect();
        assert_eq!(entries.len(), drawn.len());
        for (entry, step) in entries.iter().zip(drawn) {
            assert_eq!(
                entry.contains("skippable: true"),
                step.skippable(),
                "{step:?}"
            );
        }
    }
}
