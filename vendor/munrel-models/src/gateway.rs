// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The gateway catalog transport → [`CatalogRow`].
//!
//! Behind the `gateway` feature: a consumer that reads its rows from
//! somewhere else (a file, a mobile core, a test fixture) never links the
//! HTTP client.
//!
//! This conversion used to be hand-written once per app: copies of the same
//! fourteen fields, each free to drift. A field added to `LocalModel` and
//! forgotten in one copy arrives as `None` in the descriptor factory, which
//! silently changes how the model installs. One `impl From`, one place to
//! update.

use munrel_gateway_client::LocalModel;

use crate::CatalogRow;

impl From<&LocalModel> for CatalogRow {
    fn from(model: &LocalModel) -> Self {
        Self {
            id: model.id.clone(),
            name: model.name.clone(),
            title: model.title.clone(),
            family: model.family.clone(),
            // A catalogue row without a URL or checksum arrives as
            // `Some("")`. That empty string
            // must not survive: the descriptor factory would build an
            // artifact pointing at nothing, and a checksum that can never
            // match.
            download_url: non_empty(&model.download_url),
            sha256: non_empty(&model.sha256),
            size_bytes: model.size_bytes,
            context: model.context.clone(),
            description: model.description.clone(),
            languages: model.languages.clone(),
            speed: model.speed,
            accuracy: model.accuracy,
            recommended: model.recommended,
            size_formatted: model.size_formatted.clone(),
        }
    }
}

impl From<LocalModel> for CatalogRow {
    fn from(model: LocalModel) -> Self {
        Self::from(&model)
    }
}

fn non_empty(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_model() -> LocalModel {
        LocalModel {
            id: "whisper-large".into(),
            name: "ggml-large-v3.bin".into(),
            size_bytes: 4_096,
            download_url: Some("https://example.com/ggml-large-v3.bin".into()),
            sha256: Some("abc".into()),
            title: Some("Whisper Large v3".into()),
            family: Some("WhisperCPP".into()),
            speed: Some(51),
            accuracy: Some(95),
            wer_percent: Some(5.42),
            wer_language: Some("en".into()),
            wer_source: Some("Open ASR Leaderboard".into()),
            wer_measured_at: Some("2026-03-26T00:00:00Z".into()),
            description: Some("A model".into()),
            recommended: Some(true),
            size_formatted: Some("4 KB".into()),
            context: Some(r#"["config.json","model.gguf"]"#.into()),
            languages: Some(r#"["fr"]"#.into()),
        }
    }

    /// Every field the descriptor factory reads must survive the hop, and the
    /// catalog's empty strings must arrive as absent rather than as an empty
    /// URL or an unmatchable digest.
    #[test]
    fn a_gateway_row_converts_field_for_field() {
        let row = CatalogRow::from(&local_model());

        assert_eq!(row.id, "whisper-large");
        assert_eq!(row.name, "ggml-large-v3.bin");
        assert_eq!(row.title.as_deref(), Some("Whisper Large v3"));
        assert_eq!(row.family.as_deref(), Some("WhisperCPP"));
        assert_eq!(
            row.download_url.as_deref(),
            Some("https://example.com/ggml-large-v3.bin")
        );
        assert_eq!(row.sha256.as_deref(), Some("abc"));
        assert_eq!(row.size_bytes, 4_096);
        assert_eq!(
            row.context.as_deref(),
            Some(r#"["config.json","model.gguf"]"#)
        );
        assert_eq!(row.description.as_deref(), Some("A model"));
        assert_eq!(row.languages.as_deref(), Some(r#"["fr"]"#));
        assert_eq!(row.speed, Some(51));
        assert_eq!(row.accuracy, Some(95));
        assert_eq!(row.recommended, Some(true));
        assert_eq!(row.size_formatted.as_deref(), Some("4 KB"));

        let mut blank = local_model();
        blank.download_url = Some(String::new());
        blank.sha256 = Some("   ".into());
        let row = CatalogRow::from(blank);
        assert_eq!(row.download_url, None);
        assert_eq!(row.sha256, None);
    }
}
