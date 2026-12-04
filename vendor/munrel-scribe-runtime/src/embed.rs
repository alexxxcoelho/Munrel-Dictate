// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Embeddings on the same bundled `llama-server` Scribe ships.
//!
//! A second, independent [`LlamaServerProcess`] launched in embedding mode
//! (`--embedding`, optional `--pooling` and `--mmproj`; EmbeddingGemma 2
//! today) and queried through its OpenAI-compatible
//! `/v1/embeddings`. Never `llama-cpp-2` in-process: its ggml would collide
//! with the whisper.cpp ggml in the same binary.
//!
//! Model-specific input shaping (query instructions, EOS) is the caller's
//! job; this type embeds exactly the strings it is given.

use crate::server::{LlamaServerProcess, ServerError};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::Path, path::PathBuf, time::Duration};
use thiserror::Error;

/// Context (and physical batch) size of the embedding server. llama-server
/// embeds an input in one micro-batch, so `--ubatch-size` must cover the
/// longest single input: all three are pinned to this value.
pub const EMBEDDING_CONTEXT_TOKENS: u32 = 8192;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum EmbeddingError {
    #[error("embedding GGUF not found: {0}")]
    MissingModel(PathBuf),
    #[error(transparent)]
    Server(#[from] ServerError),
    #[error("embedding request failed: {0}")]
    Request(String),
    #[error("invalid embedding response: {0}")]
    Response(String),
}

/// What the embedding `llama-server` is started with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingServerSpec {
    pub model: PathBuf,
    /// Multimodal projector (`--mmproj`); enables [`EmbeddingServer::embed_image`].
    pub mmproj: Option<PathBuf>,
    /// `--pooling` value; `None` keeps the GGUF's own default.
    pub pooling: Option<&'static str>,
}

/// The embedding server's own `llama-server` arguments (the process adds
/// host, port and API key — see [`crate::server_args`]).
pub fn embedding_server_args(spec: &EmbeddingServerSpec) -> Vec<OsString> {
    let ctx = EMBEDDING_CONTEXT_TOKENS.to_string();
    let mut args = vec![OsString::from("--model"), spec.model.as_os_str().to_owned()];
    if let Some(mmproj) = &spec.mmproj {
        args.push(OsString::from("--mmproj"));
        args.push(mmproj.as_os_str().to_owned());
        args.push(OsString::from("--no-mmproj-offload"));
    }
    args.push(OsString::from("--embedding"));
    if let Some(pooling) = spec.pooling {
        args.push(OsString::from("--pooling"));
        args.push(OsString::from(pooling));
    }
    args.extend(
        [
            "--ctx-size",
            &ctx,
            "--batch-size",
            &ctx,
            "--ubatch-size",
            &ctx,
            "--device",
            "none",
            "--n-gpu-layers",
            "0",
            "--threads",
            "2",
            "--threads-batch",
            "2",
            "--parallel",
            "1",
            "--no-webui",
        ]
        .into_iter()
        .map(OsString::from),
    );
    args
}

pub struct EmbeddingServer {
    process: LlamaServerProcess,
    client: Client,
}

impl EmbeddingServer {
    /// Managed child identity for the embedder's orphan guard.
    pub fn process_id(&self) -> Option<u32> {
        self.process.process_id()
    }

    /// Spawns the server and blocks until it is healthy (≤ 60 s). Call from a
    /// blocking worker (`spawn_blocking`), never directly on an async task.
    pub fn load(
        server_path: impl AsRef<Path>,
        model_path: impl AsRef<Path>,
    ) -> Result<Self, EmbeddingError> {
        Self::load_spec(
            server_path,
            &EmbeddingServerSpec {
                model: model_path.as_ref().to_path_buf(),
                mmproj: None,
                pooling: Some("last"),
            },
        )
    }

    /// Like [`Self::load`] with explicit model / mmproj / pooling.
    pub fn load_spec(
        server_path: impl AsRef<Path>,
        spec: &EmbeddingServerSpec,
    ) -> Result<Self, EmbeddingError> {
        Self::load_spec_while(server_path, spec, || true)
    }

    pub fn load_spec_while(
        server_path: impl AsRef<Path>,
        spec: &EmbeddingServerSpec,
        keep_running: impl Fn() -> bool,
    ) -> Result<Self, EmbeddingError> {
        let server_path = server_path.as_ref();
        if !server_path.is_file() {
            return Err(ServerError::MissingServer(server_path.to_path_buf()).into());
        }
        if !spec.model.is_file() {
            return Err(EmbeddingError::MissingModel(spec.model.clone()));
        }
        if let Some(mmproj) = spec.mmproj.as_ref().filter(|p| !p.is_file()) {
            return Err(EmbeddingError::MissingModel(mmproj.clone()));
        }
        let process = LlamaServerProcess::spawn_while(
            server_path,
            &embedding_server_args(spec),
            STARTUP_TIMEOUT,
            keep_running,
        )?;
        Ok(Self::with_process(process))
    }

    fn with_process(process: LlamaServerProcess) -> Self {
        let client = Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { process, client }
    }

    pub fn endpoint(&self) -> &str {
        self.process.endpoint()
    }

    pub fn api_key(&self) -> &str {
        self.process.api_key()
    }

    /// Whether the owned server process is still alive.
    pub fn is_running(&self) -> bool {
        self.process.is_running()
    }

    /// Embeds `texts` in one `/v1/embeddings` call. The result is in input
    /// order and every vector is L2-normalized.
    pub async fn embed_batch(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let response = self
            .client
            .post(format!("{}/v1/embeddings", self.endpoint()))
            .bearer_auth(self.api_key())
            .json(&EmbeddingsRequest {
                input: texts,
                encoding_format: "float",
            })
            .send()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&body);
            let detail: String = detail.chars().take(300).collect();
            return Err(EmbeddingError::Request(format!("HTTP {status}: {detail}")));
        }
        parse_embeddings(&body, texts.len())
    }

    /// Embeds one PNG through the multimodal projector (server started with
    /// `mmproj`). The vector is L2-normalized like text embeddings.
    pub async fn embed_image(&self, png: &[u8]) -> Result<Vec<f32>, EmbeddingError> {
        self.embed_media(png).await
    }

    /// Embeds one audio clip (WAV bytes, 16 kHz mono recommended) through the
    /// multimodal projector. Same wire as images: llama-server (b11617, mtmd)
    /// sniffs the container via miniaudio (wav/mp3/flac), so the base64 WAV
    /// goes in `multimodal_data` behind the media marker.
    pub async fn embed_audio(&self, wav16k_mono: &[u8]) -> Result<Vec<f32>, EmbeddingError> {
        self.embed_media(wav16k_mono).await
    }

    async fn embed_media(&self, png: &[u8]) -> Result<Vec<f32>, EmbeddingError> {
        let props = self
            .client
            .get(format!("{}/props", self.endpoint()))
            .bearer_auth(self.api_key())
            .send()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        let status = props.status();
        let props_body = props
            .bytes()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        if !status.is_success() {
            return Err(EmbeddingError::Request(format!("HTTP {status} on /props")));
        }
        let marker = parse_media_marker(&props_body)?;
        let response = self
            .client
            .post(format!("{}/v1/embeddings", self.endpoint()))
            .bearer_auth(self.api_key())
            .json(&image_request_body(&marker, png))
            .send()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|e| EmbeddingError::Request(e.to_string()))?;
        if !status.is_success() {
            let detail = String::from_utf8_lossy(&body);
            let detail: String = detail.chars().take(300).collect();
            return Err(EmbeddingError::Request(format!("HTTP {status}: {detail}")));
        }
        parse_embeddings(&body, 1)?
            .pop()
            .ok_or_else(|| EmbeddingError::Response("empty embedding".into()))
    }

    /// Kills the sidecar without waiting (see [`LlamaServerProcess::shutdown`]).
    pub fn shutdown(&self) {
        self.process.shutdown();
    }

    /// Kills the sidecar and waits until the GGUF is released.
    pub fn shutdown_and_wait(&self) {
        self.process.shutdown_and_wait();
    }
}

/// `/props.media_marker` of a multimodal llama-server.
fn parse_media_marker(body: &[u8]) -> Result<String, EmbeddingError> {
    let json: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| EmbeddingError::Response(e.to_string()))?;
    json.get("media_marker")
        .and_then(|v| v.as_str())
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            EmbeddingError::Response(
                "/props has no media_marker (server started without --mmproj?)".into(),
            )
        })
}

/// `/v1/embeddings` body for one image: the marker stands for the image in
/// the prompt, the base64 PNG travels in `multimodal_data`.
fn image_request_body(marker: &str, png: &[u8]) -> serde_json::Value {
    serde_json::json!({
        "input": [{ "prompt_string": marker, "multimodal_data": [base64_encode(png)] }],
        "encoding_format": "float",
    })
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[derive(Serialize)]
struct EmbeddingsRequest<'a> {
    input: &'a [String],
    encoding_format: &'static str,
}

#[derive(Deserialize)]
struct EmbeddingsResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

/// Parses an OpenAI `/v1/embeddings` body: exactly `expected` items whose
/// indices are `0..expected` (any order), one shared non-zero dimension,
/// finite values. Returns them in index order, each L2-normalized.
pub fn parse_embeddings(body: &[u8], expected: usize) -> Result<Vec<Vec<f32>>, EmbeddingError> {
    let parsed: EmbeddingsResponse =
        serde_json::from_slice(body).map_err(|e| EmbeddingError::Response(e.to_string()))?;
    if parsed.data.len() != expected {
        return Err(EmbeddingError::Response(format!(
            "expected {expected} embeddings, got {}",
            parsed.data.len()
        )));
    }
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; expected];
    for item in parsed.data {
        let slot = slots.get_mut(item.index).ok_or_else(|| {
            EmbeddingError::Response(format!("index {} out of range", item.index))
        })?;
        if slot.is_some() {
            return Err(EmbeddingError::Response(format!(
                "duplicate index {}",
                item.index
            )));
        }
        *slot = Some(item.embedding);
    }
    let vectors: Vec<Vec<f32>> = slots.into_iter().flatten().collect();
    let dimension = vectors.first().map_or(0, Vec::len);
    if dimension == 0 {
        return Err(EmbeddingError::Response("empty embedding".into()));
    }
    let mut out = Vec::with_capacity(vectors.len());
    for mut vector in vectors {
        if vector.len() != dimension {
            return Err(EmbeddingError::Response(format!(
                "mixed dimensions {dimension} and {}",
                vector.len()
            )));
        }
        if vector.iter().any(|v| !v.is_finite()) {
            return Err(EmbeddingError::Response("non-finite value".into()));
        }
        l2_normalize(&mut vector);
        out.push(vector);
    }
    Ok(out)
}

/// Scales `vector` to unit Euclidean length; a zero vector is left as is.
pub fn l2_normalize(vector: &mut [f32]) {
    let norm = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
    if norm > 0.0 {
        vector.iter_mut().for_each(|v| *v /= norm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener},
        thread,
    };

    fn args_of(spec: &EmbeddingServerSpec) -> Vec<String> {
        embedding_server_args(spec)
            .iter()
            .map(|a| a.to_str().unwrap().to_owned())
            .collect()
    }

    fn spec(mmproj: Option<&str>, pooling: Option<&'static str>) -> EmbeddingServerSpec {
        EmbeddingServerSpec {
            model: PathBuf::from("/m/gemma.gguf"),
            mmproj: mmproj.map(PathBuf::from),
            pooling,
        }
    }

    #[test]
    fn server_args_with_pooling_and_no_mmproj() {
        assert_eq!(
            args_of(&spec(None, Some("last"))),
            [
                "--model",
                "/m/gemma.gguf",
                "--embedding",
                "--pooling",
                "last",
                "--ctx-size",
                "8192",
                "--batch-size",
                "8192",
                "--ubatch-size",
                "8192",
                "--device",
                "none",
                "--n-gpu-layers",
                "0",
                "--threads",
                "2",
                "--threads-batch",
                "2",
                "--parallel",
                "1",
                "--no-webui"
            ]
        );
    }

    #[test]
    fn server_args_omit_pooling_when_none() {
        let args = args_of(&spec(None, None));
        assert!(!args.contains(&"--pooling".to_string()));
        assert!(!args.contains(&"--mmproj".to_string()));
        assert!(args.contains(&"--embedding".to_string()));
    }

    #[test]
    fn server_args_add_mmproj_when_present() {
        let args = args_of(&spec(Some("/m/mmproj.gguf"), None));
        let i = args.iter().position(|a| a == "--mmproj").unwrap();
        assert_eq!(args[i + 1], "/m/mmproj.gguf");
        assert!(args.contains(&"--no-mmproj-offload".to_string()));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, want) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), want);
        }
    }

    #[test]
    fn image_request_body_carries_marker_and_base64() {
        let body = image_request_body("<__media__>", b"foo");
        assert_eq!(body["input"][0]["prompt_string"], "<__media__>");
        assert_eq!(
            body["input"][0]["multimodal_data"],
            serde_json::json!(["Zm9v"])
        );
        assert_eq!(body["encoding_format"], "float");
    }

    #[test]
    fn audio_request_body_is_base64_wav_behind_the_marker() {
        let wav = b"RIFF\0\0\0\0WAVE";
        let body = image_request_body("<__media__>", wav);
        assert_eq!(body["input"][0]["prompt_string"], "<__media__>");
        assert_eq!(
            body["input"][0]["multimodal_data"][0].as_str().unwrap(),
            base64_encode(wav)
        );
        assert!(base64_encode(wav).starts_with("UklGR"));
    }

    #[test]
    fn media_marker_parsing() {
        assert_eq!(
            parse_media_marker(br#"{"media_marker":"<m>"}"#).unwrap(),
            "<m>"
        );
        assert!(parse_media_marker(br#"{}"#).is_err());
        assert!(parse_media_marker(br#"{"media_marker":""}"#).is_err());
    }

    #[test]
    fn parse_orders_by_index_and_normalizes() {
        let body = br#"{"object":"list","data":[
            {"object":"embedding","index":1,"embedding":[0.0,2.0]},
            {"object":"embedding","index":0,"embedding":[3.0,4.0]}
        ],"model":"x","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
        let vectors = parse_embeddings(body, 2).unwrap();
        assert_eq!(vectors, vec![vec![0.6, 0.8], vec![0.0, 1.0]]);
    }

    #[test]
    fn parse_rejects_malformed_responses() {
        let cases: [(&[u8], usize); 6] = [
            (br#"{"data":[{"index":0,"embedding":[1.0]}]}"#, 2),
            (
                br#"{"data":[{"index":0,"embedding":[1.0]},{"index":0,"embedding":[1.0]}]}"#,
                2,
            ),
            (br#"{"data":[{"index":5,"embedding":[1.0]}]}"#, 1),
            (
                br#"{"data":[{"index":0,"embedding":[1.0]},{"index":1,"embedding":[1.0,2.0]}]}"#,
                2,
            ),
            (br#"{"data":[{"index":0,"embedding":[]}]}"#, 1),
            (br#"{"error":"boom"}"#, 1),
        ];
        for (body, expected) in cases {
            assert!(
                matches!(
                    parse_embeddings(body, expected),
                    Err(EmbeddingError::Response(_))
                ),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn zero_vector_stays_zero() {
        let mut v = vec![0.0f32; 3];
        l2_normalize(&mut v);
        assert_eq!(v, vec![0.0; 3]);
    }

    #[test]
    fn load_reports_missing_files_without_spawning() {
        assert!(matches!(
            EmbeddingServer::load("/nope/llama-server", "/nope/m.gguf"),
            Err(EmbeddingError::Server(ServerError::MissingServer(_)))
        ));
        let exe = std::env::current_exe().unwrap();
        assert!(matches!(
            EmbeddingServer::load(&exe, "/nope/m.gguf"),
            Err(EmbeddingError::MissingModel(_))
        ));
    }

    #[tokio::test]
    async fn embed_batch_posts_authenticated_openai_request() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut data = Vec::new();
            let mut buf = [0; 4096];
            let request = loop {
                let n = stream.read(&mut buf).unwrap();
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data).into_owned();
                if let Some(end) = text.find("\r\n\r\n") {
                    let len = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + len {
                        break text;
                    }
                }
            };
            let body =
                r#"{"data":[{"index":1,"embedding":[1.0,0.0]},{"index":0,"embedding":[0.0,5.0]}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
            request
        });
        let embedder = EmbeddingServer::with_process(LlamaServerProcess::unmanaged(
            format!("http://{addr}"),
            "secret",
        ));
        let vectors = embedder
            .embed_batch(&["a".to_string(), "b".to_string()])
            .await
            .unwrap();
        assert_eq!(vectors, vec![vec![0.0, 1.0], vec![1.0, 0.0]]);
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/embeddings "));
        assert!(request
            .to_ascii_lowercase()
            .contains("authorization: bearer secret"));
        let json: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(json["input"], serde_json::json!(["a", "b"]));
        assert_eq!(json["encoding_format"], "float");
    }

    #[tokio::test]
    async fn empty_batch_makes_no_request() {
        let embedder =
            EmbeddingServer::with_process(LlamaServerProcess::unmanaged("http://127.0.0.1:1", "k"));
        assert!(embedder.embed_batch(&[]).await.unwrap().is_empty());
    }
}
