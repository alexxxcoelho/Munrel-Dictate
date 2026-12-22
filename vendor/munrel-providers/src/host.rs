// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial

//! What an app gives the providers core. Blocking methods are called off the
//! UI thread. Keys are never logged.

use std::future::Future;
use std::pin::Pin;

use crate::CustomModel;

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub trait Host: Send + Sync {
    /// A stored setting; `None` = no value, or the store is unavailable.
    /// `intelligence.mode` must answer while the store is readable: the core
    /// tells « empty » from « unavailable » with it.
    fn get(&self, key: &str) -> Option<String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;

    /// Secure storage can be used; false = keys are neither read nor written.
    fn secure(&self) -> bool;
    /// The API key of a saved connection.
    fn load_key(&self, connection: &str) -> Option<String>;
    fn save_key(&self, connection: &str, key: &str) -> Result<(), String>;
    fn delete_key(&self, connection: &str) -> Result<(), String>;
    /// The API key of a protected local server (`ollama`, `lm_studio`, `vllm`).
    fn local_key(&self, server: &str) -> Option<String>;
    fn save_local_key(&self, server: &str, key: &str) -> Result<(), String>;

    /// One small request with this connection; `Err` says why it was refused.
    fn test_connection(&self, model: CustomModel, key: String) -> BoxFuture<Result<(), String>>;

    /// `(base url, access token)` of a ChatGPT sign-in, `None` = signed out.
    fn chatgpt_access(&self, profile: String) -> BoxFuture<Option<(String, String)>>;
}
