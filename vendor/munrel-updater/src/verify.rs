// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! Vérification minisign, au format de tauri-plugin-updater : la clé publique
//! et la signature arrivent en base64 de leur fichier texte complet
//! (`untrusted comment: …` + ligne de clé / de signature).

use base64::{engine::general_purpose::STANDARD, Engine};
use minisign_verify::{PublicKey, Signature};

use crate::UpdateError;

fn base64_text(value: &str, what: &str) -> Result<String, UpdateError> {
    let raw = STANDARD
        .decode(value.trim())
        .map_err(|e| UpdateError::Signature(format!("{what} : base64 invalide ({e})")))?;
    String::from_utf8(raw).map_err(|_| UpdateError::Signature(format!("{what} : texte invalide")))
}

/// `Ok(())` si `signature_b64` (base64 d'un fichier `.sig` minisign) signe
/// `data` avec la clé `pubkey_b64`.
pub fn verify_signature(
    data: &[u8],
    signature_b64: &str,
    pubkey_b64: &str,
) -> Result<(), UpdateError> {
    let key = PublicKey::decode(&base64_text(pubkey_b64, "clé publique")?)
        .map_err(|e| UpdateError::Signature(format!("clé publique illisible ({e})")))?;
    let signature = Signature::decode(&base64_text(signature_b64, "signature")?)
        .map_err(|e| UpdateError::Signature(format!("signature illisible ({e})")))?;
    // `true` : accepte aussi l'ancien format minisign non pré-haché, comme Tauri.
    key.verify(data, &signature, true)
        .map_err(|e| UpdateError::Signature(e.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A throwaway minisign key made for these tests only; its secret half was
    /// discarded right after signing [`TEST_PAYLOAD`].
    pub(crate) const TEST_PUBKEY: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDJEMkYzRTUzQTlBRDAxOTQKUldTVUFhMnBVejR2TFJpQWxrUDAyaSt1UjR0R2ZROTViNFBnamFVQ3kvR3VmVUVPUUw3SHg5cnYK";
    pub(crate) const TEST_PAYLOAD: &[u8] = b"munrel-updater test payload\n";
    /// Prehashed (`ED`) minisign signature of [`TEST_PAYLOAD`] by [`TEST_PUBKEY`].
    pub(crate) const TEST_SIGNATURE: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVTVUFhMnBVejR2TFREYUJTRmhSQWRNbUdYWlJLd3hoOGtPeTZqSXljUnVQWjg4Z0U0RDA0Njg1NXVFR0FHRzZ0R29DYkJuQWJKNHdzVXpFWXVXZWx0a09jUzJrL3EzaUE0PQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzY0NzIwMDAwCWZpbGU6dGVzdC1wYXlsb2FkLmJpbgplMjdlWS9lK212QkQzZk85YlIvRTVzRDRlWUZuV1ozUWJYOVZ4SzNpNWNzb1RoalpRUWYwUWxDcTlkRytJcEhlcEJXTUIrVkNWclQ0SXdIN2FlR05DQT09Cg==";

    #[test]
    fn test_pubkey_decodes() {
        let text = base64_text(TEST_PUBKEY, "clé").unwrap();
        assert!(text.starts_with("untrusted comment: minisign public key"));
        assert!(PublicKey::decode(&text).is_ok());
    }

    #[test]
    fn a_good_signature_is_accepted() {
        verify_signature(TEST_PAYLOAD, TEST_SIGNATURE, TEST_PUBKEY).unwrap();
    }

    #[test]
    fn a_tampered_payload_is_refused() {
        let err = verify_signature(
            b"munrel-updater test payload!\n",
            TEST_SIGNATURE,
            TEST_PUBKEY,
        )
        .unwrap_err();
        assert_eq!(err.code(), "update_signature");
    }

    #[test]
    fn garbage_signature_is_refused() {
        assert!(verify_signature(b"data", "bm9wZQ==", TEST_PUBKEY).is_err());
        assert!(verify_signature(b"data", "%%%", TEST_PUBKEY).is_err());
        assert!(verify_signature(TEST_PAYLOAD, TEST_SIGNATURE, "bm9wZQ==").is_err());
    }
}
