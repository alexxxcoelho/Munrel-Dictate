// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! The engine crates speak English (they are shared and logged); the window
//! speaks French. Every engine message the user can see goes through
//! [`engine`] (take warnings), [`delivery`] (paste / copy) or [`open`]
//! (microphone and model at start). An unknown message is still shown, with a
//! French lead-in, so nothing is ever swallowed.

/// A warning raised during a take. `None` for messages that do not concern a
/// dictation (speaker attribution belongs to recordings, not dictations).
pub fn engine(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let detail = |prefix: &str| {
        raw[prefix.len()..]
            .trim()
            .trim_matches(['(', ')'])
            .to_owned()
    };
    let lead: &[(&str, &str)] = &[
        (
            "Microphone stream failed",
            "Le micro s'est arrêté pendant la prise : l'enregistrement est interrompu.",
        ),
        (
            "The take could not be transcribed",
            "La prise n'a pas pu être transcrite.",
        ),
        (
            "The take could not be saved",
            "La prise n'a pas pu être enregistrée.",
        ),
        (
            "VAD session",
            "La détection de la parole est indisponible : la prise continue sans elle.",
        ),
    ];
    if raw.is_empty() || raw == "canceled" || raw.starts_with("Diarization skipped") {
        return None;
    }
    for (prefix, french) in lead {
        if raw.starts_with(prefix) {
            return Some((*french).to_owned());
        }
    }
    for (prefix, french) in [
        ("audio:", "Micro indisponible"),
        ("speech-to-text:", "Le modèle de dictée a échoué"),
        ("io:", "Erreur de fichier"),
    ] {
        if raw.starts_with(prefix) {
            let detail = detail(prefix);
            return Some(if detail.is_empty() {
                format!("{french}.")
            } else {
                format!("{french} ({detail}).")
            });
        }
    }
    Some(format!("Erreur du moteur de dictée : {raw}"))
}

/// Why the text was not pasted or copied.
pub fn delivery(raw: &str) -> String {
    let raw = raw.trim();
    if raw.contains("Accessibility") {
        return "Collage impossible : autorisez Munrel Dictate dans Réglages Système › Confidentialité et sécurité › Accessibilité. Le texte est dans le presse-papiers.".into();
    }
    if let Some(detail) = raw.strip_prefix("clipboard:") {
        return format!("Presse-papiers indisponible ({}).", detail.trim());
    }
    format!("Collage impossible ({raw}).")
}

/// The take could not start.
pub fn open(raw: &str) -> String {
    match engine(raw) {
        Some(message) if raw.starts_with("audio:") => message,
        Some(message) if raw.starts_with("speech-to-text:") => message,
        _ => format!("Microphone indisponible : {}", raw.trim()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_engine_messages_are_translated() {
        assert_eq!(
            engine("Microphone stream failed — recording stopped (device lost)").as_deref(),
            Some("Le micro s'est arrêté pendant la prise : l'enregistrement est interrompu.")
        );
        assert_eq!(
            engine("The take could not be transcribed: oom").as_deref(),
            Some("La prise n'a pas pu être transcrite.")
        );
        assert_eq!(
            engine("The take could not be saved: disk").as_deref(),
            Some("La prise n'a pas pu être enregistrée.")
        );
        assert!(
            engine("VAD session: Init")
                .unwrap()
                .starts_with("La détection de la parole")
        );
        assert_eq!(
            engine("audio: no input device").as_deref(),
            Some("Micro indisponible (no input device).")
        );
        assert_eq!(
            engine("speech-to-text: bad file").as_deref(),
            Some("Le modèle de dictée a échoué (bad file).")
        );
        assert_eq!(
            engine("io: denied").as_deref(),
            Some("Erreur de fichier (denied).")
        );
    }

    #[test]
    fn irrelevant_messages_are_dropped() {
        assert_eq!(
            engine("Diarization skipped: this build has no speaker attribution"),
            None
        );
        assert_eq!(engine("canceled"), None);
        assert_eq!(engine("   "), None);
    }

    #[test]
    fn unknown_messages_are_shown_with_a_french_lead() {
        assert_eq!(
            engine("weird").as_deref(),
            Some("Erreur du moteur de dictée : weird")
        );
    }

    #[test]
    fn delivery_messages() {
        assert!(
            delivery("auto-paste needs the Accessibility permission").contains("Accessibilité")
        );
        assert_eq!(
            delivery("clipboard: busy"),
            "Presse-papiers indisponible (busy)."
        );
        assert_eq!(
            delivery("SendInput failed"),
            "Collage impossible (SendInput failed)."
        );
    }

    #[test]
    fn open_messages() {
        assert_eq!(
            open("audio: no input device"),
            "Micro indisponible (no input device)."
        );
        assert_eq!(open("busy"), "Microphone indisponible : busy");
    }
}
