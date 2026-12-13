// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Gateway catalog row → [`ModelDescriptor`].
//!
//! This is the one place that decides how a model gets onto disk. Before it
//! existed, the answer was scattered across several family checks, parsers of
//! the `context` column, a `.zip` check inside the downloader and a platform
//! branch in the STT code, all of which had to be kept in sync with the
//! catalog.
//!
//! The rules here are **data-driven**: what the row says (its `context`
//! shape, its URL suffix, its checksum) decides the artifacts, the target and
//! the plan. The family string only ever selects a [`ModelKind`] and the
//! engine name. Two rows of the same category can therefore have completely
//! different installation procedures without a single `match kind` anywhere
//! downstream.

use munrel_install::{
    ArtifactDescriptor, Checksum, InstallPlan, InstallStep, InstallTarget, InstallationStrategy,
    PathRef, ResourceDescriptor,
};
use munrel_models::{CatalogRow, ModelCapability, ModelDescriptor, ModelKind, RuntimeDescriptor};
use serde::Deserialize;

use crate::builtin::SILERO_VAD_ID;
use crate::families::{POCKET_TTS_FAMILY, TTS_FAMILIES};
use crate::roots::{ModelRoots, Platform};

// ---------------------------------------------------------------------------
// Family classification
// ---------------------------------------------------------------------------

/// Gateway families that serve speech-recognition models. Both spellings of
/// the Cohere aliases are listed because the catalog carries both.
const STT_FAMILIES: [&str; 21] = [
    "WhisperCPP",
    "SherpaONNX",
    "Parakeet",
    "Nemotron",
    "ParakeetStreaming",
    "parakeet-live",
    "Cohere",
    "cohere",
    "CohereTranscribe",
    "cohere-transcribe",
    "CohereV2",
    "cohere_v2",
    "cohere-v2",
    "Granite",
    "Voxtral",
    "VoxtralRealtime",
    "Qwen3ASR",
    "CanaryQwen",
    "Moonshine",
    "MoonshineStreaming",
    "GigaAM",
];

/// Families whose models decode incrementally.
const STREAMING_FAMILIES: [&str; 5] = [
    "Nemotron",
    "ParakeetStreaming",
    "parakeet-live",
    "VoxtralRealtime",
    "MoonshineStreaming",
];

/// Attribution installed beside every Pocket language pack (CC BY 4.0).
const POCKET_NOTICES: &str = include_str!("../../munrel-models/src/pocket-notices.md");

const DIARIZATION_FAMILY: &str = "Diarization";
const WHISPER_CPP_FAMILY: &str = "WhisperCPP";
/// Families that serve a voice-activity detector. Three spellings because the
/// catalogue may use any of them and `family` is compared exactly.
const VAD_FAMILIES: [&str; 3] = ["VAD", "vad", "Silero"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Stt,
    /// An STT-kind companion: it attributes speakers, it is never picked by
    /// the user as "the model".
    Diarization,
    /// An STT-kind companion: it says where speech is, so the decoder is only
    /// ever fed audio. Never picked by the user either.
    Vad,
    Tts,
    Embed,
    Llm,
}

impl Class {
    fn kind(self) -> ModelKind {
        match self {
            Self::Stt | Self::Diarization | Self::Vad => ModelKind::Stt,
            Self::Tts => ModelKind::TtsVoice,
            Self::Embed => ModelKind::Embedding,
            Self::Llm => ModelKind::Llm,
        }
    }

    /// Installed on behalf of an STT model, never offered as a choice.
    fn is_companion(self) -> bool {
        matches!(self, Self::Diarization | Self::Vad)
    }
}

fn classify(family: &str) -> Option<Class> {
    if STT_FAMILIES.contains(&family) {
        return Some(Class::Stt);
    }
    if VAD_FAMILIES.contains(&family) {
        return Some(Class::Vad);
    }
    if TTS_FAMILIES.contains(&family) {
        return Some(Class::Tts);
    }
    match family {
        DIARIZATION_FAMILY => Some(Class::Diarization),
        "tts" => Some(Class::Tts),
        "embed" => Some(Class::Embed),
        "llm" => Some(Class::Llm),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// `context` column shapes
// ---------------------------------------------------------------------------

/// One entry of the `context` column when it carries direct download URLs.
#[derive(Debug, Deserialize)]
struct FileSpec {
    url: String,
    name: String,
    #[serde(default)]
    sha256: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

enum ContextFiles {
    /// Repo-relative paths under `download_url` (a HuggingFace repo).
    Repository(Vec<String>),
    /// Self-contained `{url,name,sha256?}` entries.
    DirectUrls(Vec<FileSpec>),
}

fn parse_context(context: &str) -> Option<ContextFiles> {
    if let Ok(paths) = serde_json::from_str::<Vec<String>>(context) {
        if !paths.is_empty() && paths.iter().all(|p| is_safe_relative_path(p)) {
            return Some(ContextFiles::Repository(paths));
        }
        return None;
    }
    let specs = serde_json::from_str::<Vec<FileSpec>>(context).ok()?;
    (!specs.is_empty() && specs.iter().all(|s| is_safe_relative_path(&s.name)))
        .then_some(ContextFiles::DirectUrls(specs))
}

/// A repo-relative path that cannot escape the model directory. Subdirectories
/// are legitimate (`onnx/model.onnx`); traversal and absolute paths are not.
/// A leading `-` is refused too: these names end up as command operands in the
/// tools a user reaches for around an install.
fn is_safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('-')
        && !path.contains('\\')
        && !path.contains('\0')
        && !std::path::Path::new(path).is_absolute()
        && path
            .split('/')
            .all(|component| !component.is_empty() && component != "." && component != "..")
}

/// A catalog row's `name` becomes a *single* directory or file name under
/// `models/<family>/`: unlike a `context` entry it may not contain `/`.
///
/// The gateway catalog is remote data. `row.name` decides where the resource
/// lands (`family_dir.join(&row.name)`) and, for a single-file row, what the
/// artifact is called — a name like `../../.ssh/authorized_keys` would place
/// an install target wherever it likes. `None` here means "this row is not
/// installable", which is exactly how an unknown family is already handled.
fn is_safe_name(name: &str) -> bool {
    is_safe_relative_path(name) && !name.contains('/')
}

// ---------------------------------------------------------------------------
// CoreML URL derivation
// ---------------------------------------------------------------------------

/// Derive the CoreML encoder URL published next to a whisper.cpp GGML model.
///
/// `…/models/ggml-large-v3-turbo-q5_0.bin`
/// → `…/models/coreml/ggml-large-v3-turbo-encoder.mlmodelc.zip`
///
/// `None` when the URL is not a `ggml-*.bin`.
pub fn derive_coreml_url_from_ggml(ggml_url: &str) -> Option<String> {
    let filename = ggml_url.split('/').next_back()?;
    if !filename.starts_with("ggml-") || !filename.ends_with(".bin") {
        return None;
    }
    let base_name = filename.strip_prefix("ggml-")?.strip_suffix(".bin")?;
    let base_name = strip_quant_suffix(base_name);
    let coreml_filename = format!("ggml-{base_name}-encoder.mlmodelc.zip");
    Some(
        ggml_url
            .replace("/models/", "/models/coreml/")
            .replace(filename, &coreml_filename),
    )
}

/// Strip a quantization suffix — the pattern `-(?:q[0-9]_[0-9kK]|fp(?:16|32))$`
/// without a `regex` dependency. `large-v3-turbo-q5_0` → `large-v3-turbo`.
fn strip_quant_suffix(name: &str) -> &str {
    if let Some(base) = name
        .strip_suffix("-fp16")
        .or_else(|| name.strip_suffix("-fp32"))
    {
        return base;
    }
    // `-q<digit>_<digit|k|K>` is exactly 5 ASCII bytes at the end.
    let bytes = name.as_bytes();
    let n = bytes.len();
    if n > 5 {
        let t = &bytes[n - 5..];
        if t[0] == b'-'
            && t[1] == b'q'
            && t[2].is_ascii_digit()
            && t[3] == b'_'
            && (t[4].is_ascii_digit() || t[4] == b'k' || t[4] == b'K')
        {
            return &name[..n - 5];
        }
    }
    name
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Turn one catalog row into a descriptor.
///
/// `None` when the row cannot be installed locally: an unknown family, an
/// `llm` row (LLMs are served, never downloaded), or a row with no download
/// URL.
/// Rewrites HuggingFace `/blob/` web URLs to `/resolve/` direct download URLs,
/// preserving any query string or fragment.
pub(crate) fn normalize_download_url(raw: &str) -> String {
    let Some((prefix, rest)) = raw
        .strip_prefix("https://huggingface.co/")
        .map(|r| ("https://huggingface.co/", r))
        .or_else(|| {
            raw.strip_prefix("https://www.huggingface.co/")
                .map(|r| ("https://www.huggingface.co/", r))
        })
    else {
        return raw.to_string();
    };
    let (path, suffix) = match rest.find(['?', '#']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.len() >= 4 && parts[2] == "blob" {
        parts[2] = "resolve";
        return format!("{prefix}{}{suffix}", parts.join("/"));
    }
    raw.to_string()
}

pub fn from_catalog_row(
    row: &CatalogRow,
    roots: &ModelRoots,
    platform: Platform,
) -> Option<ModelDescriptor> {
    let family = row.family.as_deref().unwrap_or_default();
    if !is_safe_name(&row.name) {
        tracing::warn!(
            model_id = %row.id,
            name = %row.name,
            "ignoring a catalog row whose name is not a usable single path component"
        );
        return None;
    }
    if family == crate::scribe::SCRIBE_FAMILY {
        return crate::scribe::from_catalog_row(row, roots);
    }
    let class = classify(family)?;
    if class == Class::Llm {
        // Local LLM weights are not something this installer loads: downloading
        // one would install something nothing can load.
        return None;
    }
    let kind = class.kind();

    // Previously cached gateway catalogs can still contain the retired engine.
    if class == Class::Tts && row.name.eq_ignore_ascii_case("kokoro") {
        return None;
    }

    let url = row
        .download_url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())?;
    let url = normalize_download_url(url);
    let url = url.as_str();
    // Pocket language packs (`name` = "fr") share one engine folder.
    let family_dir = if family == POCKET_TTS_FAMILY {
        roots.family_dir(kind).join("pocket")
    } else {
        roots.family_dir(kind)
    };
    let checksum = row.sha256.as_deref().and_then(Checksum::sha256);

    // The four installation procedures, selected by what the row carries —
    // never by its family.
    let (artifacts, target, mut steps, entry) = match class {
        // A companion is always the single file the row names (a GGUF for the
        // diarizer, an ONNX graph for the VAD), so its target is pinned here
        // rather than left to the `context` rules below.
        Class::Diarization | Class::Vad => single_file(row, url, &family_dir, checksum),
        _ => match row.context.as_deref().and_then(parse_context) {
            Some(ContextFiles::Repository(paths)) => {
                repository_bundle(row, url, &family_dir, &paths)
            }
            Some(ContextFiles::DirectUrls(specs)) => {
                direct_url_bundle(row, &family_dir, &specs, checksum)
            }
            None if url_path(url).to_lowercase().ends_with(".zip") => {
                zip_archive(row, url, &family_dir, checksum)
            }
            None => single_file(row, url, &family_dir, checksum),
        },
    };

    if family == POCKET_TTS_FAMILY {
        steps.push(InstallStep::WriteFile {
            path: PathRef::target("NOTICE.md"),
            contents: POCKET_NOTICES.into(),
        });
    }

    let display_name = display_name(row);
    let mut companion_ids = Vec::new();
    if class == Class::Stt {
        if platform == Platform::MacOs {
            if let Some(coreml) = companion_descriptor_coreml(row, roots) {
                companion_ids.push(coreml.id);
            }
        }
        // Every STT pipeline gates on voice activity before it decodes. A page
        // of rows replaces this with the VAD rows the gateway actually serves
        // (see `from_catalog_rows`); alone, a row can only name the built-in.
        companion_ids.push(SILERO_VAD_ID.to_string());
    }
    let model_id = row.id.clone();

    Some(ModelDescriptor {
        id: model_id.clone(),
        display_name: display_name.clone(),
        kind,
        provider: None,
        family: row.family.clone(),
        capabilities: capabilities(class, family, row),
        resource: ResourceDescriptor {
            resource_id: model_id,
            display_name,
            artifacts,
            target,
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(steps),
            },
            metadata: metadata(kind, row),
        },
        runtime: RuntimeDescriptor {
            engine: family.to_string(),
            entry,
        },
        size_bytes: (row.size_bytes > 0).then_some(row.size_bytes),
        companion_ids,
    })
}

/// Convert a whole catalog page.
///
/// Two things need the full slice rather than one row: the diarizer, which
/// every STT model lists as a companion but which is itself just another row,
/// and the macOS CoreML encoders, which must land in the registry as
/// descriptors of their own so `ensure_installed` can find them.
pub fn from_catalog_rows(
    rows: &[CatalogRow],
    roots: &ModelRoots,
    platform: Platform,
) -> Vec<ModelDescriptor> {
    // Companions come from the catalog like everything else: the VAD and the
    // diarizer are rows, not constants. `builtin::defaults` stays registered
    // as the OFFLINE fallback — the row wins whenever the gateway serves one.
    let companion_ids: Vec<String> = rows
        .iter()
        .filter(|row| {
            classify(row.family.as_deref().unwrap_or_default()).is_some_and(Class::is_companion)
        })
        .map(|row| row.id.clone())
        .collect();
    // A page that carries no VAD row leaves the pinned built-in in place; one
    // that carries some replaces it, so a model is never asked to install two
    // detectors for the same file.
    let serves_a_vad = rows.iter().any(|row| {
        classify(row.family.as_deref().unwrap_or_default()) == Some(Class::Vad)
            && from_catalog_row(row, roots, platform).is_some()
    });

    let mut out = Vec::new();
    for row in rows {
        let Some(mut descriptor) = from_catalog_row(row, roots, platform) else {
            continue;
        };
        if descriptor.kind == ModelKind::Stt && !descriptor.is_companion() {
            if serves_a_vad && !companion_ids.iter().any(|id| id == SILERO_VAD_ID) {
                descriptor.companion_ids.retain(|id| id != SILERO_VAD_ID);
            }
            for id in &companion_ids {
                if !descriptor.companion_ids.contains(id) {
                    descriptor.companion_ids.push(id.clone());
                }
            }
        }
        out.push(descriptor);
        if platform == Platform::MacOs {
            if let Some(coreml) = companion_descriptor_coreml(row, roots) {
                out.push(coreml);
            }
        }
    }
    out
}

/// The macOS CoreML encoder that accelerates a whisper.cpp GGML model.
///
/// The archive's single top-level entry IS the `.mlmodelc` directory, so the
/// plan strips it and extracts into a target already named after it — which
/// reproduces exactly the layout earlier installers left on disk:
/// `models/stt/ggml-<base>-encoder.mlmodelc/…`.
pub fn companion_descriptor_coreml(
    row: &CatalogRow,
    roots: &ModelRoots,
) -> Option<ModelDescriptor> {
    if row.family.as_deref() != Some(WHISPER_CPP_FAMILY) {
        return None;
    }
    let url = row.download_url.as_deref()?;
    let coreml_url = derive_coreml_url_from_ggml(url)?;
    let archive_name = url_file_name(&coreml_url)?;
    let encoder_name = archive_name.strip_suffix(".zip")?.to_string();
    let target = roots.family_dir(ModelKind::Stt).join(&encoder_name);

    let id = format!("{}:coreml", row.id);
    let display_name = format!("{} (CoreML encoder)", display_name(row));
    Some(ModelDescriptor {
        id: id.clone(),
        display_name: display_name.clone(),
        kind: ModelKind::Stt,
        provider: None,
        family: row.family.clone(),
        capabilities: vec![ModelCapability::Companion, ModelCapability::Gpu],
        resource: ResourceDescriptor {
            resource_id: id,
            display_name,
            artifacts: vec![ArtifactDescriptor::new("archive", coreml_url, archive_name)],
            target: InstallTarget::directory(target),
            strategy: InstallationStrategy::Plan {
                plan: InstallPlan::new(vec![InstallStep::Extract {
                    archive: PathRef::artifact("archive"),
                    into: PathRef::target_root(),
                    format: munrel_install::ArchiveFormat::Auto,
                    // The zip wraps everything in `<encoder>.mlmodelc/`, and
                    // the target IS that directory: keeping the component
                    // would nest it one level deeper than every existing
                    // install.
                    strip_components: 1,
                }]),
            },
            metadata: serde_json::json!({
                "kind": ModelKind::Stt,
                "family": row.family,
                "modelId": row.id,
                "companionOf": row.id,
            }),
        },
        runtime: RuntimeDescriptor::new(WHISPER_CPP_FAMILY),
        size_bytes: None,
        companion_ids: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// The four procedures
// ---------------------------------------------------------------------------

type Procedure = (
    Vec<ArtifactDescriptor>,
    InstallTarget,
    Vec<InstallStep>,
    Option<String>,
);

/// N files pulled from one HuggingFace repo, each kept at its repo-relative
/// path — existing installs on disk use exactly these paths.
fn repository_bundle(
    row: &CatalogRow,
    base_url: &str,
    family_dir: &std::path::Path,
    paths: &[String],
) -> Procedure {
    let base = base_url.trim_end_matches('/');
    let artifacts = paths
        .iter()
        .map(|path| {
            ArtifactDescriptor::new(
                path.clone(),
                format!("{base}/resolve/main/{path}?download=true"),
                path.clone(),
            )
        })
        .collect();
    let mut steps: Vec<InstallStep> = paths
        .iter()
        .map(|path| InstallStep::Move {
            from: PathRef::artifact(path.clone()),
            to: PathRef::target(path.clone()),
        })
        .collect();
    steps.push(InstallStep::VerifyDirectory {
        path: PathRef::target_root(),
        required_entries: paths.to_vec(),
    });
    (
        artifacts,
        InstallTarget::directory(family_dir.join(&row.name)),
        steps,
        nested_entry(paths, &row.name),
    )
}

/// N files, each with its own URL. Same on-disk shape as a repo bundle.
///
/// Each entry carries its own `sha256` when the catalog provides one. The
/// row-level `sha256`/`size_bytes` describe *the* file only when the bundle
/// has exactly one — with several artifacts there is no way to know which one
/// the row is talking about, so they are left out rather than guessed.
fn direct_url_bundle(
    row: &CatalogRow,
    family_dir: &std::path::Path,
    specs: &[FileSpec],
    row_checksum: Option<Checksum>,
) -> Procedure {
    let single = specs.len() == 1;
    let artifacts = specs
        .iter()
        .map(|spec| {
            let mut artifact = ArtifactDescriptor::new(
                spec.name.clone(),
                normalize_download_url(&spec.url),
                spec.name.clone(),
            );
            let checksum = spec
                .sha256
                .as_deref()
                .and_then(Checksum::sha256)
                .or_else(|| single.then(|| row_checksum.clone()).flatten());
            if let Some(checksum) = checksum {
                artifact = artifact.with_checksum(checksum);
            }
            let size = spec
                .size
                .or_else(|| (single && row.size_bytes > 0).then_some(row.size_bytes));
            if let Some(size) = size {
                artifact = artifact.with_expected_size(size);
            }
            artifact
        })
        .collect();
    let names: Vec<String> = specs.iter().map(|spec| spec.name.clone()).collect();
    let mut steps: Vec<InstallStep> = names
        .iter()
        .map(|name| InstallStep::Move {
            from: PathRef::artifact(name.clone()),
            to: PathRef::target(name.clone()),
        })
        .collect();
    steps.push(InstallStep::VerifyDirectory {
        path: PathRef::target_root(),
        required_entries: names.clone(),
    });
    (
        artifacts,
        InstallTarget::directory(family_dir.join(&row.name)),
        steps,
        nested_entry(&names, &row.name),
    )
}

/// One archive, unpacked into a directory named after the row.
///
/// The row's integrity fields describe the archive itself (it is the row's
/// only artifact), so they are forwarded: without them the download layer has
/// nothing to verify, and an extractor is a far worse thing to point at
/// unverified bytes than a plain file copy.
fn zip_archive(
    row: &CatalogRow,
    url: &str,
    family_dir: &std::path::Path,
    checksum: Option<Checksum>,
) -> Procedure {
    let file_name = url_file_name(url).unwrap_or_else(|| format!("{}.zip", row.name));
    let mut archive = ArtifactDescriptor::new("archive", url, file_name);
    if let Some(checksum) = checksum {
        archive = archive.with_checksum(checksum);
    }
    if row.size_bytes > 0 {
        archive = archive.with_expected_size(row.size_bytes);
    }
    (
        vec![archive],
        InstallTarget::directory(family_dir.join(&row.name)),
        vec![
            InstallStep::Extract {
                archive: PathRef::artifact("archive"),
                into: PathRef::target_root(),
                format: munrel_install::ArchiveFormat::Auto,
                strip_components: 0,
            },
            InstallStep::VerifyDirectory {
                path: PathRef::target_root(),
                required_entries: Vec::new(),
            },
        ],
        None,
    )
}

/// One file at the row's artifact name — the overwhelming majority of rows.
fn single_file(
    row: &CatalogRow,
    url: &str,
    family_dir: &std::path::Path,
    checksum: Option<Checksum>,
) -> Procedure {
    let mut artifact = ArtifactDescriptor::new("model", url, row.name.clone());
    if let Some(checksum) = checksum.clone() {
        artifact = artifact.with_checksum(checksum);
    }
    if row.size_bytes > 0 {
        artifact = artifact.with_expected_size(row.size_bytes);
    }
    (
        vec![artifact],
        InstallTarget::file(family_dir.join(&row.name)),
        vec![
            InstallStep::Move {
                from: PathRef::artifact("model"),
                to: PathRef::target_root(),
            },
            InstallStep::VerifyFile {
                path: PathRef::target_root(),
                min_size: Some(1),
                checksum,
            },
        ],
        None,
    )
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn display_name(row: &CatalogRow) -> String {
    row.title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&row.name)
        .to_string()
}

fn metadata(kind: ModelKind, row: &CatalogRow) -> serde_json::Value {
    serde_json::json!({
        "kind": kind,
        "family": row.family,
        "modelId": row.id,
    })
}

/// The path part of a URL: the query string and the fragment removed.
///
/// Every decision taken on "what the URL ends with" must be taken on this,
/// never on the raw string — `…/p.tar.gz?variant=.zip` is a gzipped tarball,
/// and treating it as a zip because of the query would run the wrong plan.
fn url_path(url: &str) -> &str {
    let without_fragment = url.split('#').next().unwrap_or(url);
    without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment)
}

/// The last path segment of a URL, query string and fragment removed.
///
/// `None` when that segment is not a usable file name — the URL is remote
/// data, and this name becomes a path under the staging directory.
fn url_file_name(url: &str) -> Option<String> {
    let segment = url_path(url).rsplit('/').next()?;
    is_safe_name(segment).then(|| segment.to_string())
}

/// The common first component of a multi-file bundle, when every file sits
/// under a directory named after the row's artifact — the "nested bundle"
/// layout the gateway's HuggingFace listings produce, and which the engines
/// must be pointed at rather than at the outer directory.
fn nested_entry(paths: &[String], name: &str) -> Option<String> {
    if name.is_empty() || paths.is_empty() {
        return None;
    }
    let prefix = format!("{name}/");
    paths
        .iter()
        .all(|path| path.starts_with(&prefix))
        .then(|| name.to_string())
}

fn capabilities(class: Class, family: &str, row: &CatalogRow) -> Vec<ModelCapability> {
    let mut caps = Vec::new();
    match class {
        Class::Stt => {
            if declares_multiple_languages(row) {
                caps.push(ModelCapability::Multilingual);
            }
            if STREAMING_FAMILIES.contains(&family) {
                caps.push(ModelCapability::Streaming);
            }
            caps.push(ModelCapability::Gpu);
            caps.push(ModelCapability::Cpu);
        }
        Class::Diarization => {
            caps.push(ModelCapability::Companion);
            caps.push(ModelCapability::SpeakerDiarization);
            caps.push(ModelCapability::Gpu);
            caps.push(ModelCapability::Cpu);
        }
        Class::Vad => {
            caps.push(ModelCapability::Companion);
            caps.push(ModelCapability::Cpu);
        }
        Class::Tts => caps.push(ModelCapability::Cpu),
        Class::Embed | Class::Llm => {}
    }
    caps
}

/// A row that declares nothing is unrestricted, which for an STT model means
/// multilingual. A row that declares exactly one language is not.
fn declares_multiple_languages(row: &CatalogRow) -> bool {
    match row.languages.as_deref() {
        None => true,
        Some(raw) => match serde_json::from_str::<Vec<String>>(raw) {
            Ok(langs) if !langs.is_empty() => langs.len() > 1,
            // A malformed or empty declaration must not narrow the model.
            _ => true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_support::row;
    use munrel_install::InstallTargetKind;

    fn roots() -> ModelRoots {
        ModelRoots::new("/models")
    }

    fn plan_of(descriptor: &ModelDescriptor) -> &[InstallStep] {
        match &descriptor.resource.strategy {
            InstallationStrategy::Plan { plan } => &plan.steps,
            InstallationStrategy::Custom { .. } => panic!("expected a declarative plan"),
        }
    }

    // (0) hardening ---------------------------------------------------------

    /// `row.name` decides the install target and the artifact file name, and
    /// it comes from the gateway. A row that cannot supply a plain single
    /// path component is not installable.
    #[test]
    fn a_row_whose_name_is_not_a_single_safe_component_produces_no_descriptor() {
        for bad in [
            "",
            ".",
            "..",
            "../tts/model",
            "a/b",
            "/etc/passwd",
            "-rf",
            "a\\b",
        ] {
            let catalog_row = row(
                "some-id",
                bad,
                "WhisperCPP",
                "https://example.com/models/ggml-base.bin",
            );
            assert!(
                from_catalog_row(&catalog_row, &roots(), Platform::Linux).is_none(),
                "name {bad:?} must not produce a descriptor"
            );
        }
        // …while an ordinary name still does.
        let good = row(
            "some-id",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        assert!(from_catalog_row(&good, &roots(), Platform::Linux).is_some());
    }

    /// The `.zip` decision is taken on the URL's *path*: a query string is not
    /// part of the file name, and treating it as one would run an extractor
    /// over a tarball.
    #[test]
    fn a_query_string_never_turns_a_tarball_into_a_zip() {
        let mut catalog_row = row(
            "bundle",
            "bundle",
            "Parakeet",
            "https://example.com/p.tar.gz?variant=.zip",
        );
        catalog_row.size_bytes = 10;
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert!(
            !plan_of(&descriptor)
                .iter()
                .any(|step| matches!(step, InstallStep::Extract { .. })),
            "a `?…=.zip` query must not select the archive plan"
        );
        assert_eq!(descriptor.resource.target.kind, InstallTargetKind::File);

        // …and a real `.zip` path still does, query or not.
        let zipped = row(
            "zipped",
            "zipped",
            "Parakeet",
            "https://example.com/p.zip?download=true",
        );
        let descriptor = from_catalog_row(&zipped, &roots(), Platform::Linux).expect("descriptor");
        assert!(matches!(
            plan_of(&descriptor).first(),
            Some(InstallStep::Extract { .. })
        ));
    }

    #[test]
    fn a_url_whose_last_segment_is_not_a_usable_file_name_falls_back_to_the_row_name() {
        assert_eq!(
            url_file_name("https://x/a/b.zip"),
            Some("b.zip".to_string())
        );
        assert_eq!(
            url_file_name("https://x/a/b.zip?download=true#frag"),
            Some("b.zip".to_string())
        );
        assert_eq!(url_file_name("https://x/a/"), None);
        assert_eq!(url_file_name("https://x/a/.."), None);
        assert_eq!(url_file_name("https://x/a/-rf"), None);

        let catalog_row = row(
            "zipped",
            "pack",
            "Parakeet",
            "https://example.com/dir/-rf.zip",
        );
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert_eq!(descriptor.resource.artifacts[0].file_name, "pack.zip");
    }

    /// An archive is the worst thing to point at unverified bytes: whatever
    /// the row knows about them must reach the download layer.
    #[test]
    fn a_zip_row_forwards_its_checksum_and_size_to_the_archive_artifact() {
        let mut catalog_row = row(
            "zipped",
            "zipped",
            "Parakeet",
            "https://example.com/pack.zip",
        );
        catalog_row.sha256 = Some("b".repeat(64));
        catalog_row.size_bytes = 4_096;

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        let artifact = &descriptor.resource.artifacts[0];
        assert_eq!(artifact.id, "archive");
        assert_eq!(artifact.expected_size, Some(4_096));
        assert_eq!(
            artifact.checksum,
            Some(Checksum::Sha256("b".repeat(64))),
            "the row's digest must reach the download layer"
        );
    }

    #[test]
    fn a_single_file_direct_url_bundle_inherits_the_rows_integrity_fields() {
        let mut catalog_row = row("bundle", "bundle", "Parakeet", "https://example.com/repo");
        catalog_row.sha256 = Some("c".repeat(64));
        catalog_row.size_bytes = 512;
        catalog_row.context =
            Some(r#"[{"url":"https://example.com/one.bin","name":"one.bin"}]"#.into());

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        let artifact = &descriptor.resource.artifacts[0];
        assert_eq!(artifact.expected_size, Some(512));
        assert_eq!(artifact.checksum, Some(Checksum::Sha256("c".repeat(64))));

        // With several files the row-level fields describe none of them.
        let mut many = catalog_row.clone();
        many.context = Some(
            r#"[{"url":"https://example.com/one.bin","name":"one.bin"},
                {"url":"https://example.com/two.bin","name":"two.bin"}]"#
                .into(),
        );
        let descriptor = from_catalog_row(&many, &roots(), Platform::Linux).expect("descriptor");
        for artifact in &descriptor.resource.artifacts {
            assert_eq!(artifact.expected_size, None);
            assert_eq!(artifact.checksum, None);
        }
    }

    // (a) ------------------------------------------------------------------

    #[test]
    fn a_whisper_ggml_row_installs_as_one_verified_file() {
        let mut catalog_row = row(
            "whisper-large-v3-turbo",
            "ggml-large-v3-turbo-q5_0.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-large-v3-turbo-q5_0.bin",
        );
        catalog_row.sha256 = Some("a".repeat(64));
        catalog_row.size_bytes = 574_000_000;

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");

        assert_eq!(descriptor.kind, ModelKind::Stt);
        assert_eq!(descriptor.resource.target.kind, InstallTargetKind::File);
        assert_eq!(
            descriptor.resource.target.path,
            std::path::PathBuf::from("/models/stt/ggml-large-v3-turbo-q5_0.bin")
        );
        assert_eq!(descriptor.resource.artifacts.len(), 1);
        let artifact = &descriptor.resource.artifacts[0];
        assert_eq!(artifact.id, "model");
        assert_eq!(artifact.file_name, "ggml-large-v3-turbo-q5_0.bin");
        assert_eq!(artifact.expected_size, Some(574_000_000));
        assert!(artifact.checksum.is_some());

        assert!(matches!(
            plan_of(&descriptor),
            [
                InstallStep::Move { .. },
                InstallStep::VerifyFile {
                    min_size: Some(1),
                    checksum: Some(_),
                    ..
                }
            ]
        ));
        assert_eq!(descriptor.runtime.engine, "WhisperCPP");
        assert!(descriptor.runtime.entry.is_none());
    }

    #[test]
    fn only_macos_gets_the_coreml_companion() {
        let catalog_row = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );

        let linux = from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert_eq!(linux.companion_ids, vec![crate::builtin::SILERO_VAD_ID]);

        let macos = from_catalog_row(&catalog_row, &roots(), Platform::MacOs).expect("descriptor");
        assert_eq!(
            macos.companion_ids,
            vec!["whisper-base:coreml", crate::builtin::SILERO_VAD_ID]
        );

        // …and the companion descriptor lands where the old downloader put it.
        let coreml = companion_descriptor_coreml(&catalog_row, &roots()).expect("companion");
        assert_eq!(coreml.id, "whisper-base:coreml");
        assert!(coreml.is_companion());
        assert_eq!(
            coreml.resource.target.path,
            std::path::PathBuf::from("/models/stt/ggml-base-encoder.mlmodelc")
        );
        assert_eq!(
            coreml.resource.artifacts[0].url,
            "https://example.com/models/coreml/ggml-base-encoder.mlmodelc.zip"
        );
        // The archive's single top-level entry IS `<encoder>.mlmodelc`, and the
        // target already carries that name: keeping the component would nest
        // the encoder one directory deeper than every existing install.
        assert!(matches!(
            plan_of(&coreml),
            [InstallStep::Extract {
                strip_components: 1,
                ..
            }]
        ));
    }

    #[test]
    fn a_non_whisper_row_never_gets_a_coreml_companion() {
        let catalog_row = row(
            "parakeet",
            "parakeet.gguf",
            "Parakeet",
            "https://example.com/models/parakeet.gguf",
        );
        assert!(companion_descriptor_coreml(&catalog_row, &roots()).is_none());
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::MacOs).expect("descriptor");
        assert_eq!(
            descriptor.companion_ids,
            vec![crate::builtin::SILERO_VAD_ID]
        );
    }

    // (b) ------------------------------------------------------------------

    #[test]
    fn a_multi_file_row_installs_as_a_directory_of_repo_relative_paths() {
        let mut catalog_row = row(
            "cohere-transcribe",
            "cohere-transcribe-03-2026",
            "Cohere",
            "https://huggingface.co/owner/repo/",
        );
        catalog_row.context = Some(
            r#"["cohere-transcribe-03-2026/model.gguf","cohere-transcribe-03-2026/tokenizer.json"]"#
                .to_string(),
        );

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");

        assert_eq!(
            descriptor.resource.target.kind,
            InstallTargetKind::Directory
        );
        assert_eq!(
            descriptor.resource.target.path,
            std::path::PathBuf::from("/models/stt/cohere-transcribe-03-2026")
        );
        assert_eq!(descriptor.resource.artifacts.len(), 2);
        assert_eq!(
            descriptor.resource.artifacts[0].url,
            "https://huggingface.co/owner/repo/resolve/main/cohere-transcribe-03-2026/model.gguf?download=true"
        );
        // The remote path is kept verbatim: existing installs on disk are laid
        // out with exactly these relative paths.
        assert_eq!(
            descriptor.resource.artifacts[0].file_name,
            "cohere-transcribe-03-2026/model.gguf"
        );

        let steps = plan_of(&descriptor);
        assert_eq!(
            steps.len(),
            3,
            "one Move per file, then one VerifyDirectory"
        );
        assert!(steps[..2]
            .iter()
            .all(|step| matches!(step, InstallStep::Move { .. })));
        match &steps[2] {
            InstallStep::VerifyDirectory {
                required_entries, ..
            } => assert_eq!(required_entries.len(), 2),
            other => panic!("expected a VerifyDirectory, got {other:?}"),
        }

        // Every file sits under a directory named after the artifact, so the
        // engine must be pointed one level in.
        assert_eq!(
            descriptor.runtime.entry.as_deref(),
            Some("cohere-transcribe-03-2026")
        );
    }

    #[test]
    fn a_flat_multi_file_bundle_has_no_nested_entry() {
        let mut catalog_row = row(
            "flat",
            "flat-bundle",
            "SherpaONNX",
            "https://huggingface.co/owner/repo",
        );
        catalog_row.context = Some(r#"["encoder.onnx","tokens.txt"]"#.to_string());
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert!(descriptor.runtime.entry.is_none());
    }

    #[test]
    fn a_direct_url_context_produces_one_artifact_per_entry() {
        let mut catalog_row = row("bundle", "bundle-dir", "Parakeet", "https://example.com/x");
        catalog_row.context = Some(format!(
            r#"[{{"url":"https://a/one.bin","name":"one.bin","sha256":"{}"}},{{"url":"https://b/two.bin","name":"two.bin"}}]"#,
            "b".repeat(64)
        ));

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert_eq!(
            descriptor.resource.target.kind,
            InstallTargetKind::Directory
        );
        assert_eq!(descriptor.resource.artifacts.len(), 2);
        assert_eq!(descriptor.resource.artifacts[0].url, "https://a/one.bin");
        assert!(descriptor.resource.artifacts[0].checksum.is_some());
        assert!(descriptor.resource.artifacts[1].checksum.is_none());
    }

    #[test]
    fn a_context_that_escapes_the_model_directory_is_rejected() {
        let mut catalog_row = row("evil", "evil", "Parakeet", "https://hf/owner/repo");
        catalog_row.context = Some(r#"["../../../etc/passwd"]"#.to_string());
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        // The traversal list is ignored, so the row falls back to a single
        // file — never to N writes outside the target.
        assert_eq!(descriptor.resource.target.kind, InstallTargetKind::File);
    }

    // (c) ------------------------------------------------------------------

    #[test]
    fn a_zip_url_is_extracted_into_a_directory() {
        let catalog_row = row(
            "sherpa",
            "sherpa-onnx-bundle",
            "SherpaONNX",
            "https://example.com/models/sherpa-onnx-bundle.zip",
        );
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");

        assert_eq!(
            descriptor.resource.target.kind,
            InstallTargetKind::Directory
        );
        assert_eq!(descriptor.resource.artifacts[0].id, "archive");
        assert_eq!(
            descriptor.resource.artifacts[0].file_name,
            "sherpa-onnx-bundle.zip"
        );
        assert!(matches!(
            plan_of(&descriptor),
            [
                InstallStep::Extract {
                    strip_components: 0,
                    ..
                },
                InstallStep::VerifyDirectory { .. }
            ]
        ));
    }

    // (d) ------------------------------------------------------------------

    #[test]
    fn a_retired_tts_row_is_never_installable_from_a_cached_catalog() {
        let stale = row(
            "kokoro-v1-82m",
            "Kokoro",
            "tts",
            "https://example.com/model",
        );
        assert!(from_catalog_row(&stale, &roots(), Platform::Linux).is_none());
    }

    #[test]
    fn a_tts_row_follows_the_ordinary_rules() {
        let catalog_row = row(
            "piper",
            "piper-en.onnx",
            "tts",
            "https://example.com/p.onnx",
        );
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert_eq!(descriptor.id, "piper");
        assert_eq!(
            descriptor.resource.target.path,
            std::path::PathBuf::from("/models/tts/piper-en.onnx")
        );
    }

    #[test]
    fn a_voice_engine_row_installs_every_listed_file_with_its_checksum_and_size() {
        for (family, name, folder) in [
            ("Supertonic", "supertonic-3", "/models/tts/supertonic-3"),
            ("PocketTTS", "fr", "/models/tts/pocket/fr"),
        ] {
            let mut catalog_row = row("voices", name, family, "https://example.com/repo");
            catalog_row.context = Some(format!(
                r#"[{{"url":"https://a/one","name":"sub/one","sha256":"{d}","size":1}},{{"url":"https://a/two","name":"two","sha256":"{d}","size":2}}]"#,
                d = "a".repeat(64)
            ));
            let descriptor =
                from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
            assert_eq!(descriptor.kind, ModelKind::TtsVoice);
            assert_eq!(
                descriptor.resource.target.path,
                std::path::PathBuf::from(folder)
            );
            let sizes: Vec<_> = descriptor
                .resource
                .artifacts
                .iter()
                .map(|a| a.expected_size)
                .collect();
            assert_eq!(sizes, [Some(1), Some(2)]);
            assert!(descriptor
                .resource
                .artifacts
                .iter()
                .all(|a| a.checksum.is_some()));
        }
    }

    // (e) / (f) ------------------------------------------------------------

    #[test]
    fn an_embedding_gguf_lands_in_the_embed_family_directory() {
        let mut catalog_row = row(
            "gemma2-embed",
            "embeddinggemma-2-Q8_0.gguf",
            "embed",
            "https://huggingface.co/org/repo/resolve/main/embeddinggemma-2-Q8_0.gguf",
        );
        catalog_row.size_bytes = 639_000_000;

        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        assert_eq!(descriptor.kind, ModelKind::Embedding);
        assert_eq!(
            descriptor.resource.target,
            InstallTarget::file("/models/embed/embeddinggemma-2-Q8_0.gguf")
        );
        // Embedding models have no VAD, no diarizer, no CoreML encoder.
        assert!(descriptor.companion_ids.is_empty());
    }

    #[test]
    fn an_llm_row_is_never_installed_locally() {
        let catalog_row = row("claude", "claude.gguf", "llm", "https://example.com/l.gguf");
        assert!(from_catalog_row(&catalog_row, &roots(), Platform::Linux).is_none());
    }

    #[test]
    fn an_unknown_family_or_a_row_without_a_url_produces_nothing() {
        let unknown = row("x", "x.bin", "Telepathy", "https://example.com/x.bin");
        assert!(from_catalog_row(&unknown, &roots(), Platform::Linux).is_none());

        let mut no_url = row("y", "y.bin", "WhisperCPP", "");
        no_url.download_url = None;
        assert!(from_catalog_row(&no_url, &roots(), Platform::Linux).is_none());
    }

    // (g) — same category, different procedures --------------------------

    #[test]
    fn two_stt_rows_of_the_same_category_get_different_installation_plans() {
        let single = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        let mut bundle = row(
            "cohere-transcribe",
            "cohere-bundle",
            "Cohere",
            "https://huggingface.co/owner/repo",
        );
        bundle.context = Some(r#"["config.json","model.gguf"]"#.to_string());

        let descriptors = from_catalog_rows(&[single, bundle], &roots(), Platform::Linux);
        let single = descriptors
            .iter()
            .find(|d| d.id == "whisper-base")
            .expect("whisper descriptor");
        let bundle = descriptors
            .iter()
            .find(|d| d.id == "cohere-transcribe")
            .expect("cohere descriptor");

        // Same UI category…
        assert_eq!(single.kind, bundle.kind);
        assert_eq!(single.kind, ModelKind::Stt);
        // …entirely different procedures, decided by the rows, not the kind.
        assert_eq!(single.resource.target.kind, InstallTargetKind::File);
        assert_eq!(bundle.resource.target.kind, InstallTargetKind::Directory);
        assert_eq!(single.resource.artifacts.len(), 1);
        assert_eq!(bundle.resource.artifacts.len(), 2);
        assert!(matches!(
            plan_of(single),
            [InstallStep::Move { .. }, InstallStep::VerifyFile { .. }]
        ));
        assert!(matches!(
            plan_of(bundle),
            [
                InstallStep::Move { .. },
                InstallStep::Move { .. },
                InstallStep::VerifyDirectory { .. }
            ]
        ));
    }

    #[test]
    fn a_diarization_row_in_the_catalog_becomes_every_stt_models_companion() {
        let whisper = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        let diarizer = row(
            "sortformer-row",
            "diar_streaming_sortformer_4spk-v2.1-Q8_0.gguf",
            "Diarization",
            "https://huggingface.co/handy/repo/resolve/main/diar.gguf",
        );

        let descriptors = from_catalog_rows(&[whisper, diarizer], &roots(), Platform::Linux);
        let whisper = descriptors
            .iter()
            .find(|d| d.id == "whisper-base")
            .expect("whisper");
        assert!(whisper
            .companion_ids
            .contains(&"sortformer-row".to_string()));
        assert!(whisper
            .companion_ids
            .contains(&crate::builtin::SILERO_VAD_ID.to_string()));

        let diarizer = descriptors
            .iter()
            .find(|d| d.id == "sortformer-row")
            .expect("diarizer");
        assert!(diarizer.is_companion());
        assert!(diarizer.has_capability(ModelCapability::SpeakerDiarization));
        // The row id IS the resource id, and it installs as a single file.
        assert_eq!(diarizer.resource.resource_id, "sortformer-row");
        assert_eq!(
            diarizer.resource.target,
            InstallTarget::file("/models/stt/diar_streaming_sortformer_4spk-v2.1-Q8_0.gguf")
        );
        // A companion never carries companions of its own.
        assert!(diarizer.companion_ids.is_empty());
    }

    /// The VAD is a catalog row like everything else — a single ONNX file, a
    /// companion, and the id every STT model of the page installs alongside
    /// itself.
    #[test]
    fn a_vad_row_in_the_catalog_becomes_every_stt_models_companion() {
        for family in ["VAD", "vad", "Silero"] {
            let whisper = row(
                "whisper-base",
                "ggml-base.bin",
                "WhisperCPP",
                "https://example.com/models/ggml-base.bin",
            );
            let vad = row(
                "silero-vad-v5.1.2",
                "silero_vad.onnx",
                family,
                "https://github.com/snakers4/silero-vad/raw/v5.1.2/silero_vad.onnx",
            );

            let descriptors = from_catalog_rows(&[whisper, vad], &roots(), Platform::Linux);
            let whisper = descriptors
                .iter()
                .find(|d| d.id == "whisper-base")
                .expect("whisper");
            assert!(
                whisper
                    .companion_ids
                    .contains(&"silero-vad-v5.1.2".to_string()),
                "`{family}` must be wired as a companion"
            );
            // The pinned built-in is REPLACED, not added to: two descriptors
            // racing to install the same file is exactly what this avoids.
            assert!(!whisper.companion_ids.contains(&SILERO_VAD_ID.to_string()));

            let vad = descriptors
                .iter()
                .find(|d| d.id == "silero-vad-v5.1.2")
                .expect("vad");
            assert_eq!(vad.kind, ModelKind::Stt);
            assert!(vad.is_companion());
            assert!(vad.has_capability(ModelCapability::Cpu));
            assert_eq!(
                vad.resource.target,
                InstallTarget::file("/models/stt/silero_vad.onnx")
            );
            // Single file: move it into place, then verify size and digest —
            // the same plan the built-in fallback carries.
            assert!(matches!(
                plan_of(vad),
                [
                    InstallStep::Move { .. },
                    InstallStep::VerifyFile {
                        min_size: Some(1),
                        ..
                    }
                ]
            ));
            assert!(vad.companion_ids.is_empty());
        }
    }

    /// Without a VAD row the built-in stays wired: an offline start, or a
    /// gateway that has not been seeded yet, must not leave the pipeline with
    /// no detector at all.
    #[test]
    fn a_page_without_a_vad_row_keeps_the_built_in_companion() {
        let whisper = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        let descriptors = from_catalog_rows(&[whisper], &roots(), Platform::Linux);
        assert_eq!(descriptors[0].companion_ids, vec![SILERO_VAD_ID]);
    }

    #[test]
    fn a_macos_catalog_page_registers_the_coreml_companions_as_descriptors() {
        let whisper = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        let ids: Vec<String> = from_catalog_rows(&[whisper], &roots(), Platform::MacOs)
            .into_iter()
            .map(|d| d.id)
            .collect();
        assert_eq!(ids, vec!["whisper-base", "whisper-base:coreml"]);
    }

    // (h) ------------------------------------------------------------------

    #[test]
    fn the_resource_metadata_describes_the_model_it_installs() {
        let catalog_row = row(
            "whisper-base",
            "ggml-base.bin",
            "WhisperCPP",
            "https://example.com/models/ggml-base.bin",
        );
        let descriptor =
            from_catalog_row(&catalog_row, &roots(), Platform::Linux).expect("descriptor");
        let metadata = &descriptor.resource.metadata;
        assert_eq!(metadata["kind"], "stt");
        assert_eq!(metadata["family"], "WhisperCPP");
        assert_eq!(metadata["modelId"], "whisper-base");
    }

    // capabilities ---------------------------------------------------------

    #[test]
    fn language_declarations_decide_multilingual_not_the_family() {
        let base = || {
            row(
                "m",
                "m.bin",
                "WhisperCPP",
                "https://example.com/models/ggml-base.bin",
            )
        };

        let undeclared = from_catalog_row(&base(), &roots(), Platform::Linux).expect("descriptor");
        assert!(undeclared.has_capability(ModelCapability::Multilingual));

        let mut single = base();
        single.languages = Some(r#"["en"]"#.to_string());
        let single = from_catalog_row(&single, &roots(), Platform::Linux).expect("descriptor");
        assert!(!single.has_capability(ModelCapability::Multilingual));

        let mut many = base();
        many.languages = Some(r#"["en","fr"]"#.to_string());
        let many = from_catalog_row(&many, &roots(), Platform::Linux).expect("descriptor");
        assert!(many.has_capability(ModelCapability::Multilingual));
    }

    #[test]
    fn streaming_families_declare_streaming_and_every_stt_declares_gpu_and_cpu() {
        let streaming = from_catalog_row(
            &row("n", "n.gguf", "Nemotron", "https://example.com/n.gguf"),
            &roots(),
            Platform::Linux,
        )
        .expect("descriptor");
        assert!(streaming.has_capability(ModelCapability::Streaming));
        assert!(streaming.has_capability(ModelCapability::Gpu));
        assert!(streaming.has_capability(ModelCapability::Cpu));

        let batch = from_catalog_row(
            &row("g", "g.gguf", "Granite", "https://example.com/g.gguf"),
            &roots(),
            Platform::Linux,
        )
        .expect("descriptor");
        assert!(!batch.has_capability(ModelCapability::Streaming));
    }

    // (i) — derivation table ----------------------------------------------

    #[test]
    fn coreml_urls_are_derived_from_the_ggml_url() {
        let cases = [
            (
                "https://example.com/models/ggml-large-v3-turbo-q5_0.bin",
                Some("https://example.com/models/coreml/ggml-large-v3-turbo-encoder.mlmodelc.zip"),
            ),
            (
                "https://example.com/models/ggml-large-v3-turbo-q8_0.bin",
                Some("https://example.com/models/coreml/ggml-large-v3-turbo-encoder.mlmodelc.zip"),
            ),
            (
                "https://example.com/models/ggml-large-v3-turbo-fp16.bin",
                Some("https://example.com/models/coreml/ggml-large-v3-turbo-encoder.mlmodelc.zip"),
            ),
            (
                "https://example.com/models/ggml-base-q5_1.bin",
                Some("https://example.com/models/coreml/ggml-base-encoder.mlmodelc.zip"),
            ),
            (
                "https://example.com/models/ggml-large-v3.bin",
                Some("https://example.com/models/coreml/ggml-large-v3-encoder.mlmodelc.zip"),
            ),
            ("https://example.com/some-model.onnx", None),
            ("https://example.com/model.gguf", None),
            ("https://example.com/not-ggml-model.bin", None),
        ];
        for (input, expected) in cases {
            assert_eq!(
                derive_coreml_url_from_ggml(input).as_deref(),
                expected,
                "input: {input}"
            );
        }
    }

    #[test]
    fn quantization_suffixes_are_stripped_like_the_original_regex() {
        // Same coverage as the regex `-(?:q[0-9]_[0-9kK]|fp(?:16|32))$`.
        assert_eq!(strip_quant_suffix("large-v3-turbo-q5_0"), "large-v3-turbo");
        assert_eq!(strip_quant_suffix("large-v3-turbo-q8_0"), "large-v3-turbo");
        assert_eq!(strip_quant_suffix("base-q4_k"), "base");
        assert_eq!(strip_quant_suffix("base-q6_K"), "base");
        assert_eq!(strip_quant_suffix("medium-fp16"), "medium");
        assert_eq!(strip_quant_suffix("medium-fp32"), "medium");
        assert_eq!(strip_quant_suffix("large-v3"), "large-v3");
        assert_eq!(strip_quant_suffix("q5_0"), "q5_0"); // no leading dash
        assert_eq!(strip_quant_suffix("base-q5_x"), "base-q5_x");
    }

    #[test]
    fn huggingface_blob_urls_are_rewritten_to_resolve() {
        assert_eq!(
            normalize_download_url("https://huggingface.co/owner/repo/blob/main/model.gguf"),
            "https://huggingface.co/owner/repo/resolve/main/model.gguf"
        );
        assert_eq!(
            normalize_download_url(
                "https://www.huggingface.co/owner/repo/blob/main/sub/model.gguf?download=true"
            ),
            "https://www.huggingface.co/owner/repo/resolve/main/sub/model.gguf?download=true"
        );
        assert_eq!(
            normalize_download_url("https://huggingface.co/owner/repo/resolve/main/model.gguf"),
            "https://huggingface.co/owner/repo/resolve/main/model.gguf"
        );
        assert_eq!(
            normalize_download_url("https://example.com/owner/repo/blob/main/model.gguf"),
            "https://example.com/owner/repo/blob/main/model.gguf"
        );
    }
}
