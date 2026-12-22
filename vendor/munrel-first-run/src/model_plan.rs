// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The onboarding's model choice: several speech models and several clean-up
//! languages are ticked, nothing downloads until the summary's button, and the
//! app is released as soon as one of each is installed (the others keep
//! downloading behind it).
//!
//! Pure: the host lists what it offers ([`Offer`]) on every poll, this keeps
//! what was ticked and asked, and says what the window shows ([`View`]).

/// One model a host can install, as it stands now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Offer {
    pub id: String,
    pub name: String,
    /// Shown beside the name (`1.6 GB`), "" when unknown.
    pub size: String,
    pub size_bytes: u64,
    /// The language a clean-up model serves (`fr`); "" for a speech model.
    pub language: String,
    pub recommended: bool,
    pub installed: bool,
    /// Downloading or installing.
    pub busy: bool,
    pub percent: i32,
    /// The last install ended in an error.
    pub failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Speech,
    Cleanup,
}

/// Where the download stands, as the summary's button reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Something ticked still has to be asked for (or no speech model is ticked).
    Choose,
    /// Asked for, not enough installed yet.
    Downloading,
    /// One speech model and one clean-up language (when any is ticked) are
    /// installed: the app can be used.
    Ready,
    /// No speech model installed and nothing left running.
    Failed,
}

impl Phase {
    /// The window's `ModelsData.onboarding-phase`.
    pub fn key(self) -> &'static str {
        match self {
            Phase::Choose => "choose",
            Phase::Downloading => "downloading",
            Phase::Ready => "ready",
            Phase::Failed => "failed",
        }
    }
}

/// An offer and whether it is ticked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub kind: Kind,
    pub offer: Offer,
    pub checked: bool,
}

/// What the window shows after a poll.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub speech: Vec<Choice>,
    pub cleanup: Vec<Choice>,
    /// The ticked models of both kinds, speech first (the summary).
    pub downloads: Vec<Choice>,
    pub phase: Phase,
    /// At least one speech model is ticked.
    pub speech_picked: bool,
    /// Ticked and not installed yet, in bytes.
    pub remaining_bytes: u64,
}

impl View {
    /// [`View::remaining_bytes`] as text, "" when nothing is left.
    pub fn remaining_size(&self) -> String {
        match self.remaining_bytes {
            0 => String::new(),
            bytes => format!("{:.1} GB", bytes as f64 / 1e9),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Installed,
    Running,
    Failed,
    Pending,
}

#[derive(Debug, Default)]
struct Selection {
    /// `None` until the host listed something (the defaults are then taken).
    ticked: Option<Vec<String>>,
    /// Asked for by the button, and whether it was seen running since.
    asked: Vec<(String, bool)>,
    /// The install was refused before it started.
    refused: Vec<String>,
    /// The first ticked model seen installed, until the host takes it.
    first: Option<Offer>,
    taken: bool,
}

impl Selection {
    fn ticked(&self, id: &str) -> bool {
        self.ticked
            .as_ref()
            .is_some_and(|ids| ids.iter().any(|t| t == id))
    }

    fn state(&self, offer: &Offer) -> State {
        if offer.installed {
            return State::Installed;
        }
        if offer.busy {
            return State::Running;
        }
        if self.refused.contains(&offer.id) {
            return State::Failed;
        }
        match self.asked.iter().any(|(id, _)| *id == offer.id) {
            true if offer.failed => State::Failed,
            true => State::Running,
            false => State::Pending,
        }
    }

    fn observe(&mut self, kind: Kind, offers: &[Offer], language: &str) {
        if self.ticked.is_none() && !offers.is_empty() {
            self.ticked = Some(defaults(kind, offers, language));
        }
        // A download seen running that stops without a result was cancelled
        // elsewhere: it has to be asked for again.
        self.asked.retain_mut(|(id, seen)| {
            let Some(offer) = offers.iter().find(|o| o.id == *id) else {
                return true;
            };
            if offer.busy {
                *seen = true;
            }
            !(*seen && !offer.busy && !offer.installed && !offer.failed)
        });
    }

    fn states<'a>(&'a self, offers: &'a [Offer]) -> impl Iterator<Item = State> + 'a {
        offers
            .iter()
            .filter(|o| self.ticked(&o.id))
            .map(|o| self.state(o))
    }

    fn choices(&self, kind: Kind, offers: &[Offer]) -> Vec<Choice> {
        offers
            .iter()
            .map(|offer| {
                let checked = self.ticked(&offer.id);
                let mut offer = offer.clone();
                // Only an install asked for here is shown as failed.
                offer.failed = checked && self.state(&offer) == State::Failed;
                Choice {
                    kind,
                    offer,
                    checked,
                }
            })
            .collect()
    }

    fn note_first(&mut self, offers: &[Offer]) {
        if !self.taken && self.first.is_none() {
            self.first = offers
                .iter()
                .find(|o| o.installed && self.ticked(&o.id))
                .cloned();
        }
    }

    fn take_first(&mut self) -> Option<Offer> {
        let first = self.first.take();
        self.taken |= first.is_some();
        first
    }
}

/// What is ticked when a list first shows: what is already there, else the
/// recommended speech model, or the clean-up of the interface language.
fn defaults(kind: Kind, offers: &[Offer], language: &str) -> Vec<String> {
    let present: Vec<String> = offers
        .iter()
        .filter(|o| o.installed || o.busy)
        .map(|o| o.id.clone())
        .collect();
    if !present.is_empty() {
        return present;
    }
    let pick = match kind {
        Kind::Speech => offers
            .iter()
            .find(|o| o.recommended)
            .or_else(|| offers.first()),
        Kind::Cleanup => {
            let language = language
                .split(['-', '_'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            offers
                .iter()
                .find(|o| o.language == language)
                .or_else(|| offers.iter().find(|o| o.language == "en"))
        }
    };
    pick.map(|o| o.id.clone()).into_iter().collect()
}

/// The name of a clean-up language, in that language.
pub fn language_name(code: &str) -> Option<&'static str> {
    Some(match code {
        "de" => "Deutsch",
        "en" => "English",
        "es" => "Español",
        "fr" => "Français",
        "it" => "Italiano",
        "nl" => "Nederlands",
        "pl" => "Polski",
        "pt" => "Português",
        "ru" => "Русский",
        "ja" => "日本語",
        "ko" => "한국어",
        "zh" => "中文",
        _ => return None,
    })
}

/// The selection of one onboarding.
#[derive(Debug, Default)]
pub struct Plan {
    speech: Selection,
    cleanup: Selection,
    started: bool,
}

impl Plan {
    fn selection(&mut self, kind: Kind) -> &mut Selection {
        match kind {
            Kind::Speech => &mut self.speech,
            Kind::Cleanup => &mut self.cleanup,
        }
    }

    /// Ticks or unticks a model.
    pub fn toggle(&mut self, kind: Kind, id: &str) {
        let ticked = self.selection(kind).ticked.get_or_insert_with(Vec::new);
        match ticked.iter().position(|t| t == id) {
            Some(i) => {
                ticked.remove(i);
            }
            None => ticked.push(id.to_owned()),
        }
    }

    /// The button was pressed once.
    pub fn started(&self) -> bool {
        self.started
    }

    /// The button: what to install now (ticked, neither installed nor
    /// running; a failed one is tried again).
    pub fn start(&mut self, speech: &[Offer], cleanup: &[Offer]) -> Vec<(Kind, String)> {
        self.started = true;
        let mut wanted = Vec::new();
        for (kind, offers) in [(Kind::Speech, speech), (Kind::Cleanup, cleanup)] {
            let selection = self.selection(kind);
            let ids: Vec<String> = offers
                .iter()
                .filter(|o| selection.ticked(&o.id))
                .filter(|o| matches!(selection.state(o), State::Pending | State::Failed))
                .map(|o| o.id.clone())
                .collect();
            for id in ids {
                selection.refused.retain(|r| *r != id);
                selection.asked.retain(|(a, _)| *a != id);
                selection.asked.push((id.clone(), false));
                wanted.push((kind, id));
            }
        }
        wanted
    }

    /// The host could not start an install asked by [`Plan::start`].
    pub fn refuse(&mut self, kind: Kind, id: &str) {
        self.selection(kind).refused.push(id.to_owned());
    }

    /// One poll: the host's lists as they are now. `language` is the interface
    /// language (the clean-up ticked by default).
    pub fn refresh(&mut self, speech: &[Offer], cleanup: &[Offer], language: &str) -> View {
        self.speech.observe(Kind::Speech, speech, language);
        self.cleanup.observe(Kind::Cleanup, cleanup, language);

        let speech_states: Vec<State> = self.speech.states(speech).collect();
        let cleanup_states: Vec<State> = self.cleanup.states(cleanup).collect();
        let all: Vec<State> = speech_states
            .iter()
            .chain(&cleanup_states)
            .copied()
            .collect();
        let speech_ready = speech_states.contains(&State::Installed);
        let cleanup_ready = cleanup_states.contains(&State::Installed)
            || cleanup_states.iter().all(|s| *s == State::Failed);
        let phase = if speech_states.is_empty() || all.contains(&State::Pending) {
            Phase::Choose
        } else if speech_ready && cleanup_ready {
            Phase::Ready
        } else if all.contains(&State::Running) {
            Phase::Downloading
        } else {
            Phase::Failed
        };
        if self.started || phase == Phase::Ready {
            self.speech.note_first(speech);
            self.cleanup.note_first(cleanup);
        }

        let speech_choices = self.speech.choices(Kind::Speech, speech);
        let cleanup_choices = self.cleanup.choices(Kind::Cleanup, cleanup);
        let downloads: Vec<Choice> = speech_choices
            .iter()
            .chain(&cleanup_choices)
            .filter(|c| c.checked)
            .cloned()
            .collect();
        View {
            speech_picked: !speech_states.is_empty(),
            remaining_bytes: downloads
                .iter()
                .filter(|c| !c.offer.installed)
                .map(|c| c.offer.size_bytes)
                .sum(),
            speech: speech_choices,
            cleanup: cleanup_choices,
            downloads,
            phase,
        }
    }

    /// The first ticked speech model installed, once: the one to use when the
    /// app has none yet.
    pub fn take_first_speech(&mut self) -> Option<Offer> {
        self.speech.take_first()
    }

    /// The first ticked clean-up language installed, once: the one to turn
    /// the clean-up on with. Re-running a completed onboarding (`completed`)
    /// without downloading gives none, the user's setting stays.
    pub fn take_first_cleanup(&mut self, completed: bool) -> Option<Offer> {
        if completed && !self.started {
            return None;
        }
        self.cleanup.take_first()
    }
}

/// Writes a [`View`] into an app's `ModelsData` global. `$choice` is the app's
/// generated `ModelChoice` type, in scope at the call.
#[macro_export]
macro_rules! apply_model_plan {
    ($choice:ident, $global:expr, $view:expr) => {{
        let g = $global;
        let view: &$crate::model_plan::View = $view;
        let list = |choices: &[$crate::model_plan::Choice]| {
            slint::ModelRc::new(slint::VecModel::from(
                choices
                    .iter()
                    .map(|c| $choice {
                        id: c.offer.id.as_str().into(),
                        name: c.offer.name.as_str().into(),
                        meta: c.offer.size.as_str().into(),
                        recommended: c.offer.recommended,
                        installed: c.offer.installed,
                        busy: c.offer.busy,
                        percent: c.offer.percent,
                        checked: c.checked,
                        failed: c.offer.failed,
                        cleanup: c.kind == $crate::model_plan::Kind::Cleanup,
                    })
                    .collect::<Vec<_>>(),
            ))
        };
        g.set_choices(list(&view.speech));
        g.set_cleanup_choices(list(&view.cleanup));
        g.set_downloads(list(&view.downloads));
        g.set_onboarding_phase(view.phase.key().into());
        g.set_speech_picked(view.speech_picked);
        g.set_download_size(view.remaining_size().into());
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(id: &str, language: &str) -> Offer {
        Offer {
            id: id.into(),
            name: id.into(),
            language: language.into(),
            size_bytes: 1,
            ..Offer::default()
        }
    }

    fn installed(mut o: Offer) -> Offer {
        o.installed = true;
        o
    }

    fn busy(mut o: Offer) -> Offer {
        o.busy = true;
        o
    }

    fn speech() -> Vec<Offer> {
        vec![
            offer("small", ""),
            Offer {
                recommended: true,
                ..offer("best", "")
            },
        ]
    }

    fn cleanup() -> Vec<Offer> {
        vec![offer("fr", "fr"), offer("en", "en")]
    }

    #[test]
    fn the_recommended_model_and_the_interface_language_are_ticked_first() {
        let view = Plan::default().refresh(&speech(), &cleanup(), "fr-CH");
        let ticked: Vec<&str> = view.downloads.iter().map(|c| c.offer.id.as_str()).collect();
        assert_eq!(ticked, ["best", "fr"]);
        assert_eq!(view.phase, Phase::Choose);
        assert_eq!(view.remaining_bytes, 2);
    }

    #[test]
    fn the_app_is_released_with_one_of_each_and_the_rest_still_downloading() {
        let mut plan = Plan::default();
        plan.refresh(&speech(), &cleanup(), "fr");
        plan.toggle(Kind::Speech, "small");
        plan.toggle(Kind::Cleanup, "en");
        assert_eq!(plan.start(&speech(), &cleanup()).len(), 4);

        let mut models = speech();
        let mut languages = cleanup();
        models[0] = installed(models[0].clone());
        models[1] = busy(models[1].clone());
        assert_eq!(
            plan.refresh(&models, &languages, "fr").phase,
            Phase::Downloading
        );
        assert_eq!(plan.take_first_speech().map(|o| o.id), Some("small".into()));
        assert_eq!(plan.take_first_cleanup(false), None);

        languages[1] = installed(languages[1].clone());
        assert_eq!(plan.refresh(&models, &languages, "fr").phase, Phase::Ready);
        assert_eq!(
            plan.take_first_cleanup(false).map(|o| o.language),
            Some("en".into())
        );
        // Taken once: a later model never replaces the first.
        models[1] = installed(models[1].clone());
        plan.refresh(&models, &languages, "fr");
        assert_eq!(plan.take_first_speech(), None);
    }

    #[test]
    fn a_clean_up_that_fails_does_not_hold_the_app() {
        let mut plan = Plan::default();
        plan.refresh(&speech(), &cleanup(), "fr");
        plan.start(&speech(), &cleanup());
        plan.refuse(Kind::Cleanup, "fr");
        let mut models = speech();
        models[1] = installed(models[1].clone());
        assert_eq!(plan.refresh(&models, &cleanup(), "fr").phase, Phase::Ready);
    }

    #[test]
    fn a_failed_speech_model_is_tried_again() {
        let mut plan = Plan::default();
        plan.refresh(&speech(), &[], "fr");
        plan.start(&speech(), &[]);
        plan.refuse(Kind::Speech, "best");
        assert_eq!(plan.refresh(&speech(), &[], "fr").phase, Phase::Failed);
        assert_eq!(
            plan.start(&speech(), &[]),
            [(Kind::Speech, "best".to_owned())]
        );
        assert_eq!(plan.refresh(&speech(), &[], "fr").phase, Phase::Downloading);
    }

    #[test]
    fn a_download_cancelled_elsewhere_is_to_be_asked_again() {
        let mut plan = Plan::default();
        plan.refresh(&speech(), &[], "fr");
        plan.start(&speech(), &[]);
        let mut models = speech();
        models[1] = busy(models[1].clone());
        plan.refresh(&models, &[], "fr");
        assert_eq!(plan.refresh(&speech(), &[], "fr").phase, Phase::Choose);
    }

    #[test]
    fn a_completed_onboarding_run_again_leaves_the_clean_up_alone_until_a_download() {
        let there = vec![installed(offer("fr", "fr"))];
        let models = vec![installed(offer("small", ""))];
        let mut plan = Plan::default();
        plan.refresh(&models, &there, "fr");
        assert_eq!(plan.take_first_cleanup(true), None);
        plan.start(&models, &there);
        assert_eq!(
            plan.take_first_cleanup(true).map(|o| o.id),
            Some("fr".into())
        );
    }

    #[test]
    fn nothing_ticked_is_not_ready_and_installed_models_are_ready_at_once() {
        let mut plan = Plan::default();
        plan.refresh(&speech(), &[], "fr");
        plan.toggle(Kind::Speech, "best");
        let view = plan.refresh(&speech(), &[], "fr");
        assert!(!view.speech_picked);
        assert_eq!(view.phase, Phase::Choose);

        let there = vec![installed(offer("small", ""))];
        assert_eq!(
            Plan::default().refresh(&there, &[], "fr").phase,
            Phase::Ready
        );
    }
}
