// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! HTTP boundary for the OAuth flows.
//!
//! Every network call in the OAuth flows goes through [`HttpTransport`] so
//! tests can inject a scripted transport (no `mockito`/`wiremock` in the
//! workspace, and the network is a runtime boundary anyway).

use anyhow::{Context, Result};
use async_trait::async_trait;

/// Minimal JSON-over-HTTP surface the OAuth flows need.
#[async_trait]
pub trait HttpTransport: Send + Sync {
    /// GET `url`, parse the body as JSON.
    async fn get_json(&self, url: &str) -> Result<serde_json::Value>;
    /// POST a JSON body, parse the response as JSON.
    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<serde_json::Value>;
    /// POST an `application/x-www-form-urlencoded` body, parse the response as JSON.
    async fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<serde_json::Value>;

    /// A form POST whose success response has no JSON body (revocation).
    async fn post_form_empty(&self, _url: &str, _form: &[(String, String)]) -> Result<()> {
        anyhow::bail!("Empty-response form POST is not supported by this transport")
    }

    /// [`Self::post_form`] with an HTTP Basic `Authorization` header
    /// (RFC 6749 §2.3.1) instead of credentials in the body — some token
    /// endpoints require this. Default forwards to `post_form` without a
    /// header, which is correct for every transport that never opts into
    /// `TokenAuthMethod::Basic`; [`ReqwestTransport`] overrides it.
    async fn post_form_basic_auth(
        &self,
        url: &str,
        form: &[(String, String)],
        _username: &str,
        _password: &str,
    ) -> Result<serde_json::Value> {
        self.post_form(url, form).await
    }
}

/// The production transport over `reqwest`.
#[derive(Clone, Default)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn post_form_empty(&self, url: &str, form: &[(String, String)]) -> Result<()> {
        self.client
            .post(url)
            .form(form)
            .send()
            .await?
            .error_for_status()?;
        Ok(())
    }

    async fn get_json(&self, url: &str) -> Result<serde_json::Value> {
        self.client
            .get(url)
            .send()
            .await
            .context("GET request failed")?
            .json()
            .await
            .context("response is not JSON")
    }

    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.client
            .post(url)
            .json(body)
            .send()
            .await
            .context("POST request failed")?
            .json()
            .await
            .context("response is not JSON")
    }

    async fn post_form(&self, url: &str, form: &[(String, String)]) -> Result<serde_json::Value> {
        self.client
            .post(url)
            .form(form)
            .send()
            .await
            .context("POST request failed")?
            .json()
            .await
            .context("response is not JSON")
    }

    async fn post_form_basic_auth(
        &self,
        url: &str,
        form: &[(String, String)],
        username: &str,
        password: &str,
    ) -> Result<serde_json::Value> {
        self.client
            .post(url)
            .basic_auth(username, Some(password))
            .form(form)
            .send()
            .await
            .context("POST request failed")?
            .json()
            .await
            .context("response is not JSON")
    }
}
