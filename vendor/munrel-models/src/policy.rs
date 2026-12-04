// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Source policy — which sourcing traits are active for a given model kind.
//!
//! The resolved policy is `static source matrix × license entitlements ×
//! user config`. UI surfaces only ever see the resolved [`SourcePolicy`]: it
//! is the policy that decides whether "add an API key" or "point an endpoint"
//! appears, never a local `if` inside a panel. Enabling a source for a kind is
//! one line in [`SourcePolicy::product`], not a UI refactor.

use crate::ModelKind;
use serde::{Deserialize, Serialize};

/// The four sourcing traits a model kind can expose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourcePolicy {
    /// Locally downloaded artifacts, supplied by us.
    pub local: bool,
    /// The gateway-provided cloud collection.
    pub cloud: bool,
    /// User-supplied API key on a known provider.
    pub byo_key: bool,
    /// User-supplied OpenAI-compatible endpoint (custom models).
    pub byo_endpoint: bool,
}

/// License-derived capabilities that gate BYO sources. The host application
/// resolves entitlements from its own license store and passes the flag in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entitlements {
    /// The "custom models" license feature — gates both BYO key and BYO
    /// endpoint.
    pub custom_models: bool,
}

/// User-level configuration affecting sourcing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserSourceConfig {
    /// Privacy mode / cloud kill switch (`cloud_disabled` config key):
    /// refuses every cloud-bound request.
    pub cloud_disabled: bool,
}

impl SourcePolicy {
    /// The static source matrix, per model kind:
    ///
    /// | Kind      | Local | Cloud | BYO key | BYO endpoint |
    /// |-----------|-------|-------|---------|--------------|
    /// | LLM       | no    | yes   | yes     | yes          |
    /// | Embedding | yes   | yes   | no      | yes          |
    /// | STT       | yes   | no    | no      | no           |
    /// | TTS voice | yes   | no    | no      | no           |
    pub fn product(kind: ModelKind) -> Self {
        match kind {
            ModelKind::Llm => Self {
                // Never a local LLM to download or run.
                local: false,
                cloud: true,
                byo_key: true,
                byo_endpoint: true,
            },
            ModelKind::Embedding => Self {
                local: true,
                cloud: true,
                byo_key: false,
                byo_endpoint: true,
            },
            ModelKind::Stt => Self {
                local: true,
                // Cloud STT is not offered. Flipping this to `true` is the
                // whole change — surfaces follow the policy.
                cloud: false,
                byo_key: false,
                byo_endpoint: false,
            },
            ModelKind::TtsVoice | ModelKind::PostProcessing => Self {
                local: true,
                cloud: false,
                byo_key: false,
                byo_endpoint: false,
            },
        }
    }

    /// Resolve the effective policy: product matrix, then entitlements, then
    /// user config. Each stage can only *restrict*, never extend.
    pub fn resolve(
        kind: ModelKind,
        entitlements: &Entitlements,
        config: &UserSourceConfig,
    ) -> Self {
        let product = Self::product(kind);
        Self {
            local: product.local,
            cloud: product.cloud && !config.cloud_disabled,
            byo_key: product.byo_key && entitlements.custom_models,
            byo_endpoint: product.byo_endpoint && entitlements.custom_models,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: Entitlements = Entitlements {
        custom_models: true,
    };
    const BASE: Entitlements = Entitlements {
        custom_models: false,
    };
    const DEFAULT_CFG: UserSourceConfig = UserSourceConfig {
        cloud_disabled: false,
    };
    const CLOUD_OFF: UserSourceConfig = UserSourceConfig {
        cloud_disabled: true,
    };

    #[test]
    fn product_matrix_llm_is_never_local() {
        let p = SourcePolicy::product(ModelKind::Llm);
        assert!(!p.local, "no local LLM");
        assert!(p.cloud && p.byo_key && p.byo_endpoint);
    }

    #[test]
    fn product_matrix_stt_is_local_with_cloud_paused() {
        let p = SourcePolicy::product(ModelKind::Stt);
        assert!(p.local, "local STT is always available");
        assert!(!p.cloud, "cloud STT is not offered");
        assert!(!p.byo_key && !p.byo_endpoint);
    }

    #[test]
    fn product_matrix_tts_voice_is_local_only() {
        let p = SourcePolicy::product(ModelKind::TtsVoice);
        assert_eq!(
            p,
            SourcePolicy {
                local: true,
                cloud: false,
                byo_key: false,
                byo_endpoint: false
            }
        );
    }

    #[test]
    fn product_matrix_embedding_allows_local_cloud_and_endpoint() {
        let p = SourcePolicy::product(ModelKind::Embedding);
        assert_eq!(
            p,
            SourcePolicy {
                local: true,
                cloud: true,
                byo_key: false,
                byo_endpoint: true
            }
        );
    }

    #[test]
    fn entitlements_gate_byo_sources_but_never_extend_the_product_matrix() {
        // Without the custom-models feature, BYO disappears everywhere.
        let llm = SourcePolicy::resolve(ModelKind::Llm, &BASE, &DEFAULT_CFG);
        assert!(!llm.byo_key && !llm.byo_endpoint);
        assert!(llm.cloud, "cloud LLM does not require an entitlement");

        // With it, only kinds the product matrix allows gain BYO.
        let llm_full = SourcePolicy::resolve(ModelKind::Llm, &FULL, &DEFAULT_CFG);
        assert!(llm_full.byo_key && llm_full.byo_endpoint);
        let stt_full = SourcePolicy::resolve(ModelKind::Stt, &FULL, &DEFAULT_CFG);
        assert!(
            !stt_full.byo_key && !stt_full.byo_endpoint,
            "an entitlement never unlocks a source the product matrix forbids"
        );
        let embed_full = SourcePolicy::resolve(ModelKind::Embedding, &FULL, &DEFAULT_CFG);
        assert!(embed_full.byo_endpoint && !embed_full.byo_key);
    }

    #[test]
    fn cloud_kill_switch_removes_cloud_from_every_kind() {
        for kind in ModelKind::ALL {
            let p = SourcePolicy::resolve(kind, &FULL, &CLOUD_OFF);
            assert!(!p.cloud, "cloud_disabled must strip cloud for {kind}");
            // Local availability is untouched by the kill switch.
            assert_eq!(p.local, SourcePolicy::product(kind).local);
        }
    }

    #[test]
    fn resolve_only_restricts_the_product_matrix() {
        for kind in ModelKind::ALL {
            let product = SourcePolicy::product(kind);
            for ent in [BASE, FULL] {
                for cfg in [DEFAULT_CFG, CLOUD_OFF] {
                    // "resolved implies allowed by the product matrix".
                    let implies = |resolved: bool, allowed: bool| !resolved || allowed;
                    let r = SourcePolicy::resolve(kind, &ent, &cfg);
                    assert!(implies(r.local, product.local));
                    assert!(implies(r.cloud, product.cloud));
                    assert!(implies(r.byo_key, product.byo_key));
                    assert!(implies(r.byo_endpoint, product.byo_endpoint));
                }
            }
        }
    }
}
