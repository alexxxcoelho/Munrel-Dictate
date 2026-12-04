// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
use std::{env, error::Error, path::PathBuf, process};

#[cfg(feature = "parakeet")]
use munrel_stt_v2::TranscriptEvent;
#[cfg(any(feature = "whisper", feature = "parakeet"))]
use munrel_stt_v2::{read_wav_mono_16khz, SAMPLE_RATE_HZ};
#[cfg(any(feature = "whisper", feature = "parakeet"))]
use std::time::Instant;

#[cfg(feature = "whisper")]
enum CliVad {
    Energy(munrel_stt_v2::EnergyVad),
    #[cfg(feature = "silero")]
    Silero(Box<munrel_stt_v2::SileroVad>),
}

#[cfg(feature = "whisper")]
impl munrel_stt_v2::VoiceActivityDetector for CliVad {
    fn observe(&mut self, mono_pcm_16khz: &[f32]) -> munrel_stt_v2::VadObservation {
        match self {
            Self::Energy(vad) => vad.observe(mono_pcm_16khz),
            #[cfg(feature = "silero")]
            Self::Silero(vad) => vad.observe(mono_pcm_16khz),
        }
    }
}

#[cfg(feature = "whisper")]
fn load_cli_vad() -> CliVad {
    #[cfg(feature = "silero")]
    if let Some(profile) = env::var_os("USERPROFILE") {
        let model = munrel_paths::data_path("models/stt/silero_vad.onnx");
        match munrel_stt_v2::SileroVad::load(&model) {
            Ok(vad) => {
                println!("vad=silero model={}", model.display());
                return CliVad::Silero(Box::new(vad));
            }
            Err(error) => eprintln!("Silero unavailable ({error}); using the RMS diagnostic VAD"),
        }
    }
    println!("vad=energy");
    CliVad::Energy(munrel_stt_v2::EnergyVad {
        reference_rms: 0.008,
    })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut arguments = env::args().skip(1);
    let Some(command) = arguments.next() else {
        print_usage();
        return Ok(());
    };
    let model = required_path(&mut arguments, "model path")?;
    let wav = required_path(&mut arguments, "WAV path")?;
    let language = arguments.next();
    if arguments.next().is_some() {
        return Err("too many arguments".into());
    }

    match command.as_str() {
        "whisper" => run_whisper(model, wav, language.as_deref()),
        "whisper-incremental" => run_whisper_incremental(model, wav, language.as_deref()),
        "parakeet" => run_parakeet(model, wav, language.as_deref()),
        _ => {
            print_usage();
            Err(format!("unknown runtime {command:?}").into())
        }
    }
}

fn required_path(
    arguments: &mut impl Iterator<Item = String>,
    label: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    arguments
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| format!("missing {label}").into())
}

fn print_usage() {
    eprintln!(
        "Usage:\n  stt-v2-demo whisper <model.bin> <audio.wav> [language]\n  stt-v2-demo whisper-incremental <model.bin> <audio.wav> [language]\n  stt-v2-demo parakeet <model-dir> <audio.wav> [locale]"
    );
}

#[cfg(feature = "whisper")]
fn run_whisper_incremental(
    model: PathBuf,
    wav: PathBuf,
    language: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    use munrel_stt_v2::{VadBatchConfig, VadBatchSession, WhisperConfig, WhisperTranscoder};

    whisper_rs::install_logging_hooks();
    let audio = read_wav_mono_16khz(&wav)?;
    println!(
        "audio={} samples ({:.3}s at {} Hz)",
        audio.len(),
        audio.len() as f64 / SAMPLE_RATE_HZ as f64,
        SAMPLE_RATE_HZ
    );
    let load_started = Instant::now();
    let runtime = WhisperTranscoder::load(
        model,
        WhisperConfig {
            language: language.map(str::to_owned),
            ..WhisperConfig::default()
        },
    )?;
    println!("model_load_ms={}", load_started.elapsed().as_millis());

    let processing_started = Instant::now();
    let mut session = VadBatchSession::new(load_cli_vad(), runtime, VadBatchConfig::default())?;
    print_vad_batch_events(&session.push_audio(&audio)?);
    let latest_decode = session
        .latest_preview()
        .map_or_else(String::new, munrel_stt_v2::VadBatchSegment::text);
    println!("latest_decode={latest_decode}");
    println!("last_preview={}", session.display_text());

    let final_decode_started = Instant::now();
    print_vad_batch_events(&session.finish()?);
    let final_decode_ms = final_decode_started.elapsed().as_millis();
    let stats = session.stats();
    println!("final={}", session.committed_text());
    println!("preview_decodes={}", stats.preview_decodes);
    println!("endpoint_decodes={}", stats.segment_decodes);
    println!(
        "discarded_noise_endpoints={}",
        stats.discarded_noise_endpoints
    );
    println!("final_decode_ms={final_decode_ms}");
    println!(
        "total_compute_ms={}",
        processing_started.elapsed().as_millis()
    );
    Ok(())
}

#[cfg(feature = "whisper")]
fn print_vad_batch_events(events: &[munrel_stt_v2::VadBatchEvent]) {
    use munrel_stt_v2::{EndpointReason, VadBatchEvent};

    for event in events {
        match event {
            VadBatchEvent::SpeechEndpoint(signal) => {
                let label = match signal.reason {
                    EndpointReason::Silence => "vad_span_ms",
                    EndpointReason::MaximumDuration => "hard_cut_span_ms",
                    EndpointReason::ExplicitStop => "stop_span_ms",
                };
                println!(
                    "{label}={}..{} speech_ms={}",
                    signal.retained_audio.start * 1000 / SAMPLE_RATE_HZ as u64,
                    signal.retained_audio.end * 1000 / SAMPLE_RATE_HZ as u64,
                    signal.speech_samples * 1000 / SAMPLE_RATE_HZ as u64
                );
            }
            VadBatchEvent::SegmentCommitted(segment) => println!(
                "committed_span_ms={}..{}",
                segment.audio.start * 1000 / SAMPLE_RATE_HZ as u64,
                segment.audio.end * 1000 / SAMPLE_RATE_HZ as u64
            ),
            VadBatchEvent::PreviewReplaced(_) | VadBatchEvent::NoiseEndpointDiscarded(_) => {}
        }
    }
}

#[cfg(not(feature = "whisper"))]
fn run_whisper_incremental(
    _model: PathBuf,
    _wav: PathBuf,
    _language: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    Err("Whisper runtime is not compiled; enable `whisper` or `whisper-vulkan`".into())
}

#[cfg(feature = "whisper")]
fn run_whisper(model: PathBuf, wav: PathBuf, language: Option<&str>) -> Result<(), Box<dyn Error>> {
    use munrel_stt_v2::{
        words_to_text, BatchTranscoder, DecodeWindow, SampleSpan, WhisperConfig, WhisperTranscoder,
    };

    whisper_rs::install_logging_hooks();
    let audio = read_wav_mono_16khz(&wav)?;
    println!(
        "audio={} samples ({:.3}s at {} Hz)",
        audio.len(),
        audio.len() as f64 / SAMPLE_RATE_HZ as f64,
        SAMPLE_RATE_HZ
    );
    let load_started = Instant::now();
    let mut runtime = WhisperTranscoder::load(
        model,
        WhisperConfig {
            language: language.map(str::to_owned),
            ..WhisperConfig::default()
        },
    )?;
    println!("model_load_ms={}", load_started.elapsed().as_millis());

    let end = audio.len() as u64;
    let window = DecodeWindow {
        audio: SampleSpan::new(0, end),
        context: SampleSpan::new(0, 0),
        eligible: SampleSpan::new(0, end),
        unstable_tail: SampleSpan::new(end, end),
    };
    let decode_started = Instant::now();
    let words = runtime.transcribe_window(&audio, window)?;
    let elapsed = decode_started.elapsed();
    println!("decode_ms={}", elapsed.as_millis());
    println!(
        "rtf={:.4}",
        elapsed.as_secs_f64() / (audio.len() as f64 / SAMPLE_RATE_HZ as f64)
    );
    println!("final={}", words_to_text(&words));
    for word in words {
        println!(
            "word={} start_ms={} end_ms={} confidence={:?}",
            word.text,
            word.span.start * 1_000 / SAMPLE_RATE_HZ as u64,
            word.span.end * 1_000 / SAMPLE_RATE_HZ as u64,
            word.confidence
        );
    }
    Ok(())
}

#[cfg(not(feature = "whisper"))]
fn run_whisper(
    _model: PathBuf,
    _wav: PathBuf,
    _language: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    Err("Whisper runtime is not compiled; enable `whisper` or `whisper-vulkan`".into())
}

#[cfg(feature = "parakeet")]
fn run_parakeet(
    model: PathBuf,
    wav: PathBuf,
    language: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    use munrel_stt_v2::{
        NativeStreamingSession, NativeStreamingTranscoder, ParakeetLoadOptions, ParakeetRuntime,
    };

    let audio = read_wav_mono_16khz(&wav)?;
    println!(
        "audio={} samples ({:.3}s at {} Hz)",
        audio.len(),
        audio.len() as f64 / SAMPLE_RATE_HZ as f64,
        SAMPLE_RATE_HZ
    );
    let _ = ort::init().with_name("munrel-stt-v2-cli").commit();
    let load_started = Instant::now();
    let runtime = ParakeetRuntime::load_with_options(
        model,
        ParakeetLoadOptions {
            target_language: language.or(Some("fr-FR")).map(str::to_owned),
            execution: parakeet_execution(),
            ..ParakeetLoadOptions::default()
        },
    )?;
    println!("model_load_ms={}", load_started.elapsed().as_millis());
    println!("model_chunk_samples={}", runtime.model_chunk_samples());

    let mut session = runtime.start()?;
    let stream_started = Instant::now();
    for delta in audio.chunks(320) {
        print_events(session.push_audio(delta)?);
    }
    let stream_elapsed = stream_started.elapsed();
    let stop_started = Instant::now();
    print_events(session.finish()?);
    println!("stream_compute_ms={}", stream_elapsed.as_millis());
    println!("stop_to_final_ms={}", stop_started.elapsed().as_millis());
    println!("finish_state={:?}", session.finish_state());
    Ok(())
}

#[cfg(all(feature = "parakeet", feature = "parakeet-directml"))]
fn parakeet_execution() -> Option<parakeet_rs::ExecutionConfig> {
    use ort::ep::{directml::PerformancePreference, DirectML, CPU};
    Some(
        parakeet_rs::ExecutionConfig::new().with_custom_configure(|builder| {
            Ok(builder
                .with_memory_pattern(false)?
                .with_parallel_execution(false)?
                .with_execution_providers([
                    DirectML::default()
                        .with_performance_preference(PerformancePreference::HighPerformance)
                        .build()
                        .error_on_failure(),
                    CPU::default().build().error_on_failure(),
                ])?)
        }),
    )
}

#[cfg(all(feature = "parakeet", not(feature = "parakeet-directml")))]
fn parakeet_execution() -> Option<parakeet_rs::ExecutionConfig> {
    None
}

#[cfg(not(feature = "parakeet"))]
fn run_parakeet(
    _model: PathBuf,
    _wav: PathBuf,
    _language: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    Err("Parakeet runtime is not compiled; enable `parakeet` or `parakeet-directml`".into())
}

#[cfg(feature = "parakeet")]
fn print_events(events: Vec<TranscriptEvent>) {
    for event in events {
        match event {
            TranscriptEvent::Partial {
                committed_text,
                provisional_text,
            } => println!("partial={committed_text}{provisional_text}"),
            TranscriptEvent::Final { text, .. } => println!("final={text}"),
            TranscriptEvent::Committed { committed_text, .. } => {
                println!("committed={committed_text}")
            }
            TranscriptEvent::Endpoint { .. } => {}
        }
    }
}
