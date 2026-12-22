// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Scribe cleanup of a dictation: one switch, one control line.
//!
//! The Munrel apps offer a single setting, « Nettoyage Scribe » on or off.
//! When it is on, every dictation is sent with [`DICTATION_CONTROL`]:
//! `semi-formal` (fillers and hesitations removed, self-corrections applied,
//! numbers as digits, casing and punctuation), `prose` (the text stays the
//! sentences that were said, in paragraphs) and `general` (no forced e-mail
//! layout).
//!
//! Not `lists`: on the small model it turned an unpunctuated run of speech
//! into a bulleted list, one bullet per clause (2026-12-04, a plain spoken
//! message came back as eleven bullets). The model follows this closed control line only: it does
//! not follow free instructions and does not translate, so there is nothing
//! else to choose.
//!
//! The guard ([`crate::verify_for_language`]) still decides: an output that
//! drops or invents content is rejected and the recognised text is kept.

use crate::{Context, Fault, ScribeControl, ScribeRequest, Severity, Structure, Styling};

/// The control line every dictation is cleaned with.
pub const DICTATION_CONTROL: ScribeControl = ScribeControl {
    styling: Styling::SemiFormal,
    structure: Structure::Prose,
    context: Context::General,
};

/// The request for cleaning `text` dictated in `language`, with the context
/// terms the host collected (may be empty).
pub fn dictation_request<I, S>(
    text: impl Into<String>,
    language: impl Into<String>,
    terms: I,
) -> ScribeRequest
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut request = ScribeRequest::for_language(text, language).with_terms(terms);
    request.control = DICTATION_CONTROL;
    request
}

/// The throwaway request a freshly loaded model is warmed up with: a take's
/// control line and one word.
pub(crate) fn warm_up_request(language: &str) -> ScribeRequest {
    let word = if language.eq_ignore_ascii_case("en") {
        "hello"
    } else {
        "bonjour"
    };
    dictation_request(word, language, Vec::<String>::new())
}

/// Whether an output with these guard faults is kept: only warnings are
/// tolerated, any serious or critical fault gives the recognised text back.
pub fn guard_accepts(faults: &[Fault]) -> bool {
    faults
        .iter()
        .all(|fault| fault.severity == Severity::Warning)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::verify_for_language;

    #[test]
    fn the_dictation_control_line_is_fixed() {
        let request = dictation_request("euh bonjour", "fr", Vec::<String>::new());
        assert_eq!(
            request.user_prompt(),
            "[Styling: semi-formal] [Structure: prose] [Context: general] [Lang: fr]\neuh bonjour"
        );
        let english = dictation_request("hello", "en", ["Munrel"]);
        assert_eq!(english.control, DICTATION_CONTROL);
        assert_eq!(english.terms, vec!["Munrel".to_owned()]);
    }

    #[test]
    fn the_warm_up_uses_the_control_line_of_a_take() {
        assert!(warm_up_request("en")
            .user_prompt()
            .ends_with("[Lang: en]\nhello"));
        assert!(warm_up_request("fr")
            .user_prompt()
            .ends_with("[Lang: fr]\nbonjour"));
    }

    /// Six fictional French dictations and what the small Scribe model
    /// returned for them (temperature 0) with the `lists` control line they
    /// were recorded with ([`RECORDED_WITH`]). They pin the guard: the
    /// self-correction applied, and a content loss never reaching the user.
    /// The control line the cases below were recorded with.
    const RECORDED_WITH: ScribeControl = ScribeControl {
        styling: Styling::SemiFormal,
        structure: Structure::Lists,
        context: Context::General,
    };

    struct Case {
        id: &'static str,
        input: &'static str,
        output: &'static str,
    }

    const CASES: [Case; 6] = [
        Case {
            id: "t1-message",
            input: "bonjour claire euh merci pour ton retour sur le planning. je te propose qu'on se voie jeudi, non pardon vendredi, à dix heures pour valider le planning, et euh ensuite j'envoie la version finale à toute l'équipe dans la foulée. tu me dis si ça te va. belle journée, sam",
            output: "Bonjour Claire,\n\nMerci pour ton retour sur le planning. Je te propose qu'on se voie vendredi, à 10h pour valider le planning.\n\nEnsuite, j'envoie la version finale à toute l'équipe dans la foulée. Tu me dis si ça te va.\n\nBelle journée, sam.",
        },
        Case {
            id: "t2-meeting-points",
            input: "alors pour la réunion de demain il y a trois points euh d'abord le budget du premier trimestre qui est validé, ensuite il faut relancer le fournisseur pour les écrans parce qu'on n'a toujours pas de date de livraison, et enfin euh on doit choisir la date de la démo, je pense que le douze décembre c'est bien",
            output: "Pour la réunion de demain, il y a 3 points :\n- le budget du premier trimestre qui est validé ;\n- il faut relancer le fournisseur pour les écrans parce qu'on n'a toujours pas de date de livraison ;\n- il faut choisir la date de la démo, je pense que le 12 décembre c'est bien.",
        },
        Case {
            id: "t3-shopping",
            input: "il faut que j'achète des tomates du pain du lait euh deux paquets de pâtes du café et du papier toilette et aussi passer à la pharmacie",
            output: "Il faut que j'achète des tomates, du pain, du lait, deux paquets de pâtes, du café et du papier toilette. Et aussi passer à la pharmacie.",
        },
        Case {
            id: "t4-technical-note",
            input: "note pour moi euh vérifier la latence sur le build windows, on est à huit cents millisecondes au lieu de quatre cents, c'est peut-être le, comment dire, le resampler ou alors le vad silero, il faudrait comparer avec parakeet v trois et regarder les logs de jeudi",
            output: "Note pour moi :\n- vérifier la latence sur le build Windows, on est à 800 millisecondes au lieu de 400, c'est peut-être le resampler ou alors le VAD Silero, il faudrait comparer avec Parakeet V3 et regarder les logs de jeudi.",
        },
        Case {
            id: "t5-personal-message",
            input: "ok ok je pars dans dix minutes, je, je serai là vers vingt heures, tu peux, tu peux sortir les pizzas du congélateur s'il te plaît, et dis à léa que j'ai bien récupéré son chargeur",
            output: "Dix minutes, je serai là vers 20h, tu peux sortir les pizzas du congélateur s'il te plaît, et dis à Léa que j'ai bien récupéré son chargeur.",
        },
        Case {
            id: "t6-formal-email",
            input: "madame dupont, euh suite à notre échange de ce matin je vous confirme que la livraison des deux cents unités aura lieu le quinze janvier. vous trouverez en pièce jointe le bon de commande mis à jour. n'hésitez pas à revenir vers moi si besoin. bien cordialement, sam martin",
            output: "Madame Dupont, suite à notre échange de ce matin, je vous confirme que la livraison des 200 unités aura lieu le 15 janvier. Vous trouverez en pièce jointe le bon de commande mis à jour. N'hésitez pas à revenir vers moi si besoin.\n\nBien cordialement,\nSam Martin",
        },
    ];

    /// What the user gets for a case: the model's output when the guard
    /// accepts it, the recognised text otherwise (the runtime's rule).
    fn delivered(case: &Case) -> String {
        let faults = verify_for_language(case.input, case.output, &RECORDED_WITH, "fr", &[]);
        if guard_accepts(&faults) {
            case.output.to_owned()
        } else {
            case.input.to_owned()
        }
    }

    fn case(id: &str) -> &'static Case {
        CASES.iter().find(|case| case.id == id).expect("case")
    }

    #[test]
    fn a_self_correction_keeps_only_the_corrected_day() {
        let text = delivered(case("t1-message"));
        assert!(text.contains("vendredi"), "{text}");
        assert!(!text.contains("jeudi"), "{text}");
    }

    #[test]
    fn a_content_loss_never_reaches_the_user() {
        // The model dropped « je pars dans » here: either the guard rejects
        // the output, or what is delivered still says the speaker is leaving.
        let text = delivered(case("t5-personal-message"));
        assert!(text.contains("pars"), "content lost: {text}");
    }

    #[test]
    fn the_good_cleanups_are_kept() {
        for id in [
            "t1-message",
            "t2-meeting-points",
            "t3-shopping",
            "t4-technical-note",
            "t6-formal-email",
        ] {
            let case = case(id);
            let faults = verify_for_language(case.input, case.output, &RECORDED_WITH, "fr", &[]);
            assert!(guard_accepts(&faults), "{id}: {faults:?}");
        }
    }
}
