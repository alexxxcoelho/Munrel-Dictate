// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! The single ONNX Runtime environment of the process.
//!
//! Since ort 2.0.0-rc.14 a session is built from an explicit
//! `ort::environment::Environment` (`Session::builder(&env)`), and
//! `EnvironmentBuilder::build()` fails when an environment was already created
//! in the process. Every in-process ONNX consumer (a reranker, a Silero voice
//! activity detector, ...) must therefore go through [`environment`] instead
//! of calling `ort::init()` itself.

use std::sync::OnceLock;

use ort::environment::Environment;

static ENVIRONMENT: OnceLock<Result<Environment, String>> = OnceLock::new();

/// Returns the shared environment, creating it on first use. The environment
/// is kept alive for the whole process.
pub fn environment() -> Result<&'static Environment, ort::Error> {
    ENVIRONMENT
        .get_or_init(|| {
            ort::init()
                .with_name("munrel")
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|message| ort::Error::new(message.clone()))
}
