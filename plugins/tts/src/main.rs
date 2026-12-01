#![forbid(unsafe_code)]
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

//! Direct local text-to-speech integration.
//!
//! This plugin embeds the speech engine library in its own isolated process. It
//! deliberately has no HTTP server, WebSocket transport, token flow, admin
//! account, or server-side playback queue: synthesis produces a WAV inside
//! the plugin data directory and playback is delegated to TikTools through
//! an `audio-play` host intent.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant, SystemTime},
};

mod asr;
mod audioio;
mod engine;
mod reverb;

use asr::AsrEngine;
use engine::{SynthesisRequest, TtsEngine};
use reverb::ReverbEngine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tiktools_audio_rodio::{AudioEngine, Overlap};
use tiktools_plugin_sdk::prelude::*;

const DEFAULT_INFERENCE_STEPS: usize = 5;
const GENERATED_MAX_AGE: Duration = Duration::from_secs(60 * 60);
const GENERATED_MAX_BYTES: u64 = 64 * 1024 * 1024;

enum LoadedEngine {
    Supertonic(Arc<TtsEngine>),
    Reverb(Arc<ReverbEngine>),
}

impl Clone for LoadedEngine {
    fn clone(&self) -> Self {
        match self {
            Self::Supertonic(engine) => Self::Supertonic(Arc::clone(engine)),
            Self::Reverb(engine) => Self::Reverb(Arc::clone(engine)),
        }
    }
}

impl LoadedEngine {
    fn provider_id(&self) -> &'static str {
        match self {
            Self::Supertonic(engine) => engine.provider_id(),
            Self::Reverb(_) => reverb::PROVIDER_ID,
        }
    }

    fn voices(&self) -> Vec<String> {
        match self {
            Self::Supertonic(engine) => engine.voices().map(str::to_owned).collect(),
            Self::Reverb(_) => vec!["clone".to_owned()],
        }
    }

    fn synthesize(&self, request: &SynthesisRequest) -> anyhow::Result<engine::SynthesisResult> {
        match self {
            Self::Supertonic(engine) => engine.synthesize(request),
            Self::Reverb(engine) => engine.synthesize(request),
        }
    }
}

#[derive(Clone, Default)]
enum EngineState {
    #[default]
    Idle,
    Downloading {
        provider: String,
        progress: f32,
    },
    Loading {
        provider: String,
    },
    Ready(LoadedEngine),
    Failed {
        provider: String,
        error: String,
    },
}

fn state_provider(state: &EngineState) -> Option<&str> {
    match state {
        EngineState::Downloading { provider, .. }
        | EngineState::Loading { provider }
        | EngineState::Failed { provider, .. } => Some(provider),
        EngineState::Ready(engine) => Some(engine.provider_id()),
        EngineState::Idle => None,
    }
}

#[derive(Clone, Default)]
enum AsrState {
    #[default]
    Idle,
    Downloading {
        progress: f32,
    },
    Loading,
    Ready(Arc<AsrEngine>),
    Failed(String),
}

#[derive(Default)]
struct LocalTtsPlugin {
    state: Arc<Mutex<EngineState>>,
    asr_state: Arc<Mutex<AsrState>>,
    audio: AudioEngine,
    data_dir: Option<PathBuf>,
}

impl Plugin for LocalTtsPlugin {
    fn initialize(&mut self, _context: &PluginContext) -> PluginResult<()> {
        let data_dir = tiktools_plugin_sdk::process::data_dir()?.join("tts");
        fs::create_dir_all(data_dir.join("models")).map_err(|error| {
            PluginError::other(format!("could not create model directory: {error}"))
        })?;
        fs::create_dir_all(data_dir.join("generated")).map_err(|error| {
            PluginError::other(format!("could not create generated directory: {error}"))
        })?;
        self.data_dir = Some(data_dir);
        Ok(())
    }

    fn action(&mut self, _context: &PluginContext, call: ActionCall) -> PluginResult<ActionResult> {
        match call.action_type() {
            Some("tts.prepare") => self.prepare(&call),
            Some("tts.status") => self.status(&call),
            Some("tts.speak") => self.speak(&call),
            Some("tts.audio-play") => self.play_audio(call.config()),
            Some("tts.audio-pause") => self.pause_audio(),
            Some("tts.audio-resume") => self.resume_audio(),
            Some("tts.audio-stop") => self.stop_audio(),
            Some("tts.audio-download") => self.audio_download(call.config()),
            Some("tts.audio-convert") => self.audio_convert(call.config()),
            Some("tts.asr-prepare") => self.asr_prepare(),
            Some("tts.asr-status") => self.asr_status(),
            Some("tts.asr-transcribe") => self.asr_transcribe(call.config()),
            Some("tts.reference-prepare") => self.reference_prepare(call.config()),
            Some("tts.doctor") => self.doctor(),
            Some("tts.quickstart") => self.quickstart(call.config()),
            Some(action) => Err(PluginError::unsupported(action)),
            None => Err(PluginError::invalid_request("action has no typeId")),
        }
    }
}

impl LocalTtsPlugin {
    fn prepare(&mut self, call: &ActionCall) -> PluginResult<ActionResult> {
        let provider = provider_name(call.config(), "supertonic")?;
        self.start_preparation(&provider)?;
        match self.engine_state()? {
            EngineState::Ready(engine) if engine.provider_id() == provider => {
                Ok(ActionResult::summary("Local TTS is ready").result(json!({
                    "ready": true,
                    "provider": engine.provider_id(),
                    "voices": engine.voices(),
                })))
            }
            EngineState::Failed {
                provider: failed_provider,
                error,
            } if failed_provider == provider => Err(PluginError::other(format!(
                "model preparation failed: {error}"
            ))),
            state => Ok(ActionResult::summary(preparation_summary(&state))
                .result(preparation_result(&state))),
        }
    }

    fn status(&mut self, call: &ActionCall) -> PluginResult<ActionResult> {
        let requested_provider = provider_name(call.config(), "supertonic")?;
        let data_dir = self.data_dir()?;
        let model_dir = data_dir.join("models");
        let generated_dir = data_dir.join("generated");
        let generated_files = fs::read_dir(&generated_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_file())
                    .count()
            })
            .unwrap_or_default();
        let state = self.engine_state()?;
        let provider_matches = state_provider(&state) == Some(requested_provider.as_str());
        let ready = provider_matches && matches!(state, EngineState::Ready(_));
        let reported_state = if provider_matches {
            &state
        } else {
            &EngineState::Idle
        };
        Ok(ActionResult::summary(if ready {
            "Local TTS is ready".to_owned()
        } else {
            preparation_summary(reported_state)
        })
        .result(json!({
            "provider": requested_provider,
            "ready": ready,
            "modelDir": model_dir,
            "generatedDir": generated_dir,
            "generatedFiles": generated_files,
            "preparation": preparation_result(reported_state),
        })))
    }

    fn speak(&mut self, call: &ActionCall) -> PluginResult<ActionResult> {
        let mut rendered = Value::Object(call.config().clone());
        render_templates(&mut rendered, &call.event);
        let config = rendered.as_object().expect("config object");
        let text = required_string(config, "text")?;
        let text = strip_prefix(&text, optional_string(config, "stripPrefix").as_deref());
        if text.is_empty() {
            return Err(PluginError::invalid_request(
                "text is empty after stripPrefix",
            ));
        }

        let voice = optional_string(config, "voice").unwrap_or_else(|| "F1".to_owned());
        let language = optional_string(config, "language").unwrap_or_else(|| "en".to_owned());
        let provider = provider_name(config, "supertonic")?;
        let inference_steps = optional_u64(config, "inferenceSteps")
            .unwrap_or(DEFAULT_INFERENCE_STEPS as u64) as usize;
        let volume = optional_f32(config, "volume").unwrap_or(1.0);
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err(PluginError::invalid_request(
                "volume must be between 0 and 1",
            ));
        }
        let overlap = match optional_string(config, "overlap").as_deref() {
            None | Some("allow") => AudioOverlap::Allow,
            Some("restart") => AudioOverlap::Restart,
            Some("drop") => AudioOverlap::Drop,
            Some(value) => {
                return Err(PluginError::invalid_request(format!(
                    "unsupported overlap mode: {value}"
                )));
            }
        };

        let request = SynthesisRequest {
            text,
            language,
            voice,
            inference_steps,
            reference_audio: optional_string(config, "referenceAudio"),
            reference_transcript: optional_string(config, "referenceTranscript"),
            seed: optional_u64(config, "seed"),
        };
        request
            .validate()
            .map_err(|error| PluginError::invalid_request(error.to_string()))?;

        self.start_preparation(&provider)?;
        let cached = provider_models_cached(provider.as_str(), &self.data_dir()?.join("models"));
        let ready_deadline = Instant::now() + Duration::from_secs(20);
        let engine = loop {
            match self.engine_state()? {
                EngineState::Ready(engine) if engine.provider_id() == provider => break engine,
                EngineState::Downloading { provider: active, .. } | EngineState::Loading { provider: active }
                    if active == provider && cached && Instant::now() < ready_deadline =>
                {
                    thread::sleep(Duration::from_millis(200));
                }
                state => {
                    return Err(PluginError::other(format!(
                        "speech model is not ready: {}. Run prepare and wait for status to become ready.",
                        preparation_summary(&state)
                    )))
                }
            }
        };
        let output = engine
            .synthesize(&request)
            .map_err(|error| PluginError::other(format!("speech synthesis failed: {error}")))?;
        let generated_dir = self.data_dir()?.join("generated");
        prune_generated(&generated_dir);
        let path = write_wav(&generated_dir, &output.wav)?;
        let path_string = path.to_string_lossy().into_owned();

        Ok(ActionResult::summary("Speech synthesized")
            .result(json!({
                "provider": engine.provider_id(),
                "sampleRate": output.sample_rate,
                "bytes": output.wav.len(),
                "path": path_string,
            }))
            .intent(HostIntent::audio_play(
                AudioPlayIntent::from_path(path_string)
                    .volume(volume)
                    .overlap(overlap),
            )))
    }

    fn audio_download(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        let url = required_string(config, "url")?;
        let download_dir = self.data_dir()?.join("references/downloads");
        let (path, bytes, content_type) = audioio::download_audio(&url, &download_dir)
            .map_err(|error| PluginError::other(format!("audio download failed: {error}")))?;
        Ok(ActionResult::summary("Audio downloaded").result(json!({
            "path": path,
            "bytes": bytes,
            "contentType": content_type,
        })))
    }

    fn audio_convert(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        let (path, converted, bytes) = self.convert_audio(config, false)?;
        Ok(
            ActionResult::summary("Audio converted to WAV").result(json!({
                "path": path,
                "bytes": bytes,
                "sampleRate": converted.sample_rate,
                "channels": converted.channels,
                "sourceDuration": converted.source_duration,
                "duration": converted.samples.len() as f64 / f64::from(converted.sample_rate),
            })),
        )
    }

    fn reference_prepare(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        let (path, converted, bytes) = self.convert_audio(config, true)?;
        let engine = self.ready_asr_engine()?;
        let language = asr::validate_language(optional_string(config, "language").as_deref())
            .map_err(|error| PluginError::invalid_request(error.to_string()))?;
        let wav = fs::read(&path).map_err(|error| {
            PluginError::other(format!("could not read converted WAV: {error}"))
        })?;
        let transcription = engine
            .transcribe_wav(&wav, language.as_deref())
            .map_err(|error| PluginError::other(format!("ASR transcription failed: {error}")))?;
        let transcript = transcription.text.trim().to_owned();
        let reverb_language = language
            .as_deref()
            .filter(|value| reverb::LANGUAGES.contains(value))
            .or(
                if reverb::LANGUAGES.contains(&transcription.language.as_str()) {
                    Some(transcription.language.as_str())
                } else {
                    None
                },
            )
            .ok_or_else(|| {
                PluginError::invalid_request(format!(
                    "ASR language '{}' is not supported by reverb-tts; pass language as one of {}",
                    transcription.language,
                    reverb::LANGUAGES.join(", ")
                ))
            })?;
        if transcript.is_empty() {
            return Err(PluginError::other(
                "ASR produced an empty reference transcript",
            ));
        }
        let path_string = path.to_string_lossy().into_owned();
        Ok(
            ActionResult::summary("Reference audio and transcript prepared").result(json!({
                "referenceAudio": path_string,
                "referenceTranscript": transcript,
                "language": transcription.language,
                "duration": transcription.duration,
                "sampleRate": converted.sample_rate,
                "sourceDuration": converted.source_duration,
                "bytes": bytes,
                "speakConfig": {
                    "provider": reverb::PROVIDER_ID,
                    "referenceAudio": path_string,
                    "referenceTranscript": transcript,
                    "language": reverb_language,
                },
            })),
        )
    }

    fn doctor(&mut self) -> PluginResult<ActionResult> {
        let data_dir = self.data_dir()?;
        let model_dir = data_dir.join("models");
        let generated_dir = data_dir.join("generated");
        let reference_dir = data_dir.join("references");
        let engine_state = self.engine_state()?;
        let asr_state = self.asr_state_snapshot()?;
        let active_provider = state_provider(&engine_state);
        let providers = ["supertonic", reverb::PROVIDER_ID]
            .into_iter()
            .map(|provider| {
                let cached = provider_models_cached(provider, &model_dir);
                let active = active_provider == Some(provider);
                json!({
                    "provider": provider,
                    "cached": cached,
                    "active": active,
                    "ready": active && matches!(&engine_state, EngineState::Ready(_)),
                })
            })
            .collect::<Vec<_>>();
        let asr_cached = asr::manifest::FILES.iter().all(|(path, size, _)| {
            let path = model_dir.join("asr").join(path);
            path.is_file()
                && fs::metadata(&path)
                    .map(|metadata| metadata.len() == *size)
                    .unwrap_or(false)
        });
        let mut reference_files = Vec::new();
        let mut reference_count = 0_usize;
        let mut reference_bytes = 0_u64;
        if let Ok(entries) = fs::read_dir(&reference_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("wav") {
                    continue;
                }
                let bytes = entry
                    .metadata()
                    .map(|metadata| metadata.len())
                    .unwrap_or_default();
                reference_count += 1;
                reference_bytes += bytes;
                if reference_files.len() < 5 {
                    reference_files.push(json!({
                        "path": path,
                        "bytes": bytes,
                    }));
                }
            }
        }
        let generated_files = fs::read_dir(&generated_dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| entry.path().is_file())
                    .count()
            })
            .unwrap_or_default();
        let mut next_steps = Vec::new();
        if !providers
            .iter()
            .any(|provider| provider["ready"].as_bool().unwrap_or(false))
        {
            next_steps.push("Run `tiktools plugin tts prepare --live` for Supertonic, or `tiktools plugin tts prepare --live --params '{\"provider\":\"reverb-tts\"}'` for cloning.");
        }
        if !matches!(&asr_state, AsrState::Ready(_)) {
            next_steps.push("Run `tiktools plugin tts asr-prepare --live` before preparing references with ASR.");
        }
        if reference_count == 0 {
            next_steps.push("Create a voice reference with `tiktools plugin tts reference-prepare` or the guided `quickstart` command.");
        }
        if next_steps.is_empty() {
            next_steps.push("TTS is ready; run `tiktools plugin tts speak --live --params '{\"text\":\"hello\"}'` or pass a reverb-tts speakConfig.");
        }
        let ok = !matches!(&engine_state, EngineState::Failed { .. })
            && !matches!(&asr_state, AsrState::Failed(_));
        Ok(ActionResult::summary(if ok {
            "TTS doctor checks completed"
        } else {
            "TTS doctor found preparation errors"
        })
        .result(json!({
            "ok": ok,
            "dataDir": data_dir,
            "modelDir": model_dir,
            "generatedDir": generated_dir,
            "generatedFiles": generated_files,
            "referenceDir": reference_dir,
            "referenceCount": reference_count,
            "referenceBytes": reference_bytes,
            "references": reference_files,
            "activeProvider": active_provider,
            "providers": providers,
            "ttsPreparation": preparation_result(&engine_state),
            "asr": {
                "cached": asr_cached,
                "ready": matches!(&asr_state, AsrState::Ready(_)),
                "model": asr::MODEL_ID,
                "preparation": asr_preparation_result(&asr_state),
            },
            "nextSteps": next_steps,
        })))
    }

    fn quickstart(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        // Prepare the reference before reserving the Reverb provider in this
        // process: input/conversion errors then leave the provider choice free,
        // and deterministic reference filenames keep retries idempotent.
        self.ready_asr_engine_within(Duration::from_secs(150))
            .map_err(|error| {
                PluginError::other(format!(
                "{error} Model downloads continue in the background; re-run quickstart to continue."
            ))
            })?;
        let reference = self.reference_prepare(config)?;
        let reference_result = reference.result.clone().unwrap_or(Value::Null);
        let speak_config = quickstart_speak_config(&reference_result, config)?;
        self.wait_for_engine(reverb::PROVIDER_ID, Duration::from_secs(150))
            .map_err(|error| {
                PluginError::other(format!(
                "{error} Model downloads continue in the background; re-run quickstart to continue."
            ))
            })?;
        let params_json =
            serde_json::to_string(&Value::Object(speak_config.clone())).map_err(|error| {
                PluginError::other(format!("could not serialize speak config: {error}"))
            })?;
        let command = format!(
            "tiktools plugin tts speak --live --params {}",
            shell_quote(&params_json)
        );
        if !optional_bool(config, "play").unwrap_or(true) {
            return Ok(
                ActionResult::summary("Voice reference prepared").result(json!({
                    "reference": reference_result,
                    "speakConfig": speak_config,
                    "command": command,
                    "synthesized": false,
                })),
            );
        }
        let call = ActionCall {
            action: json!({
                "typeId": "tts.speak",
                "config": speak_config.clone(),
            }),
            event: Value::Null,
        };
        let mut speech = self.speak(&call)?;
        let speech_result = speech.result.clone().unwrap_or(Value::Null);
        speech.result = Some(json!({
            "reference": reference_result,
            "speech": speech_result,
            "speakConfig": speak_config,
            "command": command,
            "synthesized": true,
        }));
        Ok(speech)
    }

    fn wait_for_engine(&mut self, provider: &str, timeout: Duration) -> PluginResult<LoadedEngine> {
        self.start_preparation(provider)?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.engine_state()? {
                EngineState::Ready(engine) if engine.provider_id() == provider => {
                    return Ok(engine)
                }
                EngineState::Failed {
                    provider: failed,
                    error,
                } if failed == provider => {
                    return Err(PluginError::other(format!(
                        "model preparation failed: {error}"
                    )));
                }
                EngineState::Downloading { .. } | EngineState::Loading { .. }
                    if Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(500));
                }
                state => {
                    return Err(PluginError::other(format!(
                        "timed out waiting for speech model: {}",
                        preparation_summary(&state)
                    )));
                }
            }
        }
    }

    fn convert_audio(
        &self,
        config: &Map<String, Value>,
        enforce_reference_duration: bool,
    ) -> PluginResult<(PathBuf, audioio::ConvertedAudio, usize)> {
        let input = self.resolve_audio_input(config)?;
        let cleanup_download = optional_string(config, "url").is_some();
        let start = optional_f64(config, "startSeconds").unwrap_or(0.0);
        let duration = optional_f64(config, "durationSeconds");
        let content_hash = hash_file_hex(&input).map_err(|error| {
            if cleanup_download {
                let _ = fs::remove_file(&input);
            }
            PluginError::other(format!("could not read input audio: {error}"))
        })?;
        let converted = audioio::decode_and_resample(&input, start, duration)
            .map_err(|error| PluginError::other(format!("audio conversion failed: {error}")));
        if cleanup_download {
            let _ = fs::remove_file(&input);
        }
        let converted = converted?;
        let seconds = converted.samples.len() as f64 / f64::from(converted.sample_rate);
        if enforce_reference_duration && !(2.0..=30.0).contains(&seconds) {
            return Err(PluginError::invalid_request(format!(
                "reference audio must be 2-30 seconds after trimming (got {seconds:.1}s); use startSeconds/durationSeconds"
            )));
        }
        let wav = asr::encode_wav_16bit_mono(&converted.samples, converted.sample_rate)
            .map_err(|error| PluginError::other(format!("could not encode WAV: {error}")))?;
        let reference_dir = self.data_dir()?.join("references");
        fs::create_dir_all(&reference_dir).map_err(|error| {
            PluginError::other(format!("could not create reference directory: {error}"))
        })?;
        let name = reference_name(&content_hash, start, duration);
        let path = reference_dir.join(format!("reference-{name}.wav"));
        fs::write(&path, &wav).map_err(|error| {
            PluginError::other(format!("could not write reference WAV: {error}"))
        })?;
        Ok((path, converted, wav.len()))
    }

    fn resolve_audio_input(&self, config: &Map<String, Value>) -> PluginResult<PathBuf> {
        if let Some(url) = optional_string(config, "url") {
            let download_dir = self.data_dir()?.join("references/downloads");
            let (path, _, _) = audioio::download_audio(&url, &download_dir)
                .map_err(|error| PluginError::other(format!("audio download failed: {error}")))?;
            return Ok(path);
        }
        let value = ["path", "filePath", "audioPath"]
            .into_iter()
            .find_map(|key| optional_string(config, key))
            .ok_or_else(|| PluginError::invalid_request("missing path or url"))?;
        let path = PathBuf::from(value);
        if path.is_absolute() {
            Ok(path)
        } else {
            Ok(std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path))
        }
    }

    fn asr_prepare(&mut self) -> PluginResult<ActionResult> {
        self.start_asr_preparation()?;
        let state = self.asr_state_snapshot()?;
        if matches!(state, AsrState::Failed(_)) {
            return Err(PluginError::other(asr_preparation_summary(&state)));
        }
        Ok(ActionResult::summary(asr_preparation_summary(&state))
            .result(asr_preparation_result(&state)))
    }

    fn asr_status(&mut self) -> PluginResult<ActionResult> {
        let state = self.asr_state_snapshot()?;
        Ok(
            ActionResult::summary(asr_preparation_summary(&state)).result(json!({
                "ready": matches!(state, AsrState::Ready(_)),
                "model": asr::MODEL_ID,
                "languages": asr::SUPPORTED_LANGUAGES,
                "preparation": asr_preparation_result(&state),
            })),
        )
    }

    fn asr_transcribe(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        let path = self.resolve_audio_input(config)?;
        let extension = path
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if !extension.eq_ignore_ascii_case("wav") {
            return Err(PluginError::invalid_request(
                "asr-transcribe expects a WAV file; run audio-convert first for other formats",
            ));
        }
        let bytes = fs::read(&path)
            .map_err(|error| PluginError::other(format!("could not read WAV: {error}")))?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(PluginError::invalid_request("WAV input exceeds 64 MiB"));
        }
        let language = asr::validate_language(optional_string(config, "language").as_deref())
            .map_err(|error| PluginError::invalid_request(error.to_string()))?;
        let engine = self.ready_asr_engine()?;
        let transcription = engine
            .transcribe_wav(&bytes, language.as_deref())
            .map_err(|error| PluginError::other(format!("ASR transcription failed: {error}")))?;
        Ok(ActionResult::summary("Audio transcribed").result(json!({
            "text": transcription.text,
            "language": transcription.language,
            "duration": transcription.duration,
        })))
    }

    fn ready_asr_engine(&mut self) -> PluginResult<Arc<AsrEngine>> {
        self.ready_asr_engine_within(Duration::from_secs(20))
    }

    fn ready_asr_engine_within(&mut self, timeout: Duration) -> PluginResult<Arc<AsrEngine>> {
        self.start_asr_preparation()?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.asr_state_snapshot()? {
                AsrState::Ready(engine) => return Ok(engine),
                AsrState::Downloading { .. } | AsrState::Loading if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(200));
                }
                state => {
                    return Err(PluginError::other(format!(
                        "ASR model is not ready: {}. Run asr-prepare and wait for asr-status to become ready.",
                        asr_preparation_summary(&state)
                    )))
                }
            }
        }
    }

    fn asr_state_snapshot(&self) -> PluginResult<AsrState> {
        Ok(self
            .asr_state
            .lock()
            .map_err(|_| PluginError::other("ASR state lock poisoned"))?
            .clone())
    }

    fn start_asr_preparation(&mut self) -> PluginResult<()> {
        let mut state = self
            .asr_state
            .lock()
            .map_err(|_| PluginError::other("ASR state lock poisoned"))?;
        if matches!(
            *state,
            AsrState::Downloading { .. } | AsrState::Loading | AsrState::Ready(_)
        ) {
            return Ok(());
        }
        let model_dir = self.data_dir()?.join("models/asr");
        let worker_state = Arc::clone(&self.asr_state);
        *state = AsrState::Downloading { progress: 0.0 };
        drop(state);
        let spawn_result = thread::Builder::new()
            .name("tts-asr-preparation".to_owned())
            .spawn(move || {
                let progress_state = Arc::clone(&worker_state);
                let result = asr::ensure_models(&model_dir, move |progress| {
                    if let Ok(mut state) = progress_state.lock() {
                        *state = if progress >= 1.0 {
                            AsrState::Loading
                        } else {
                            AsrState::Downloading { progress }
                        };
                    }
                })
                .and_then(|_| AsrEngine::load(&model_dir));
                match result {
                    Ok(engine) => {
                        if let Ok(mut state) = worker_state.lock() {
                            *state = AsrState::Ready(Arc::new(engine));
                        }
                    }
                    Err(error) => {
                        if let Ok(mut state) = worker_state.lock() {
                            *state = AsrState::Failed(error.to_string());
                        }
                    }
                }
            });
        if let Err(error) = spawn_result {
            let message = format!("could not start ASR preparation worker: {error}");
            if let Ok(mut state) = self.asr_state.lock() {
                *state = AsrState::Failed(message.clone());
            }
            return Err(PluginError::other(message));
        }
        Ok(())
    }

    fn play_audio(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        let file_ref = file_reference(config)
            .ok_or_else(|| PluginError::invalid_request("audio action has no file reference"))?;
        let file_ref = if let Some(path) = file_ref.as_str() {
            MediaFileRef::from_path(path)
        } else {
            serde_json::from_value(file_ref).map_err(|error| {
                PluginError::invalid_request(format!("invalid audio file reference: {error}"))
            })?
        };
        let volume = optional_f32(config, "volume").unwrap_or(1.0);
        if !volume.is_finite() || !(0.0..=1.0).contains(&volume) {
            return Err(PluginError::invalid_request(
                "volume must be between 0 and 1",
            ));
        }
        let overlap = match optional_string(config, "overlap").as_deref() {
            Some("restart") => Overlap::Restart,
            Some("drop") => Overlap::Drop,
            _ => Overlap::Allow,
        };
        let outcome = self
            .audio
            .play_file(Path::new(&file_ref.path), volume, overlap)
            .map_err(|error| PluginError::other(error.to_string()))?;
        let summary = if outcome.played {
            format!("played {}", file_ref.name)
        } else {
            format!(
                "skipped {}{}",
                file_ref.name,
                outcome
                    .reason
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default()
            )
        };
        Ok(ActionResult::summary(summary).result(json!({
            "played": outcome.played,
            "reason": outcome.reason,
            "activePlayers": outcome.active_players,
        })))
    }

    fn pause_audio(&mut self) -> PluginResult<ActionResult> {
        let paused = self
            .audio
            .pause_all()
            .map_err(|error| PluginError::other(error.to_string()))?;
        let (active, total_paused) = self
            .audio
            .playback_state()
            .map_err(|error| PluginError::other(error.to_string()))?;
        Ok(
            ActionResult::summary(format!("paused {paused} player(s)")).result(json!({
                "paused": paused,
                "activePlayers": active,
                "pausedPlayers": total_paused,
            })),
        )
    }

    fn resume_audio(&mut self) -> PluginResult<ActionResult> {
        let resumed = self
            .audio
            .resume_all()
            .map_err(|error| PluginError::other(error.to_string()))?;
        let (active, paused) = self
            .audio
            .playback_state()
            .map_err(|error| PluginError::other(error.to_string()))?;
        Ok(
            ActionResult::summary(format!("resumed {resumed} player(s)")).result(json!({
                "resumed": resumed,
                "activePlayers": active,
                "pausedPlayers": paused,
            })),
        )
    }

    fn stop_audio(&mut self) -> PluginResult<ActionResult> {
        let stopped = self
            .audio
            .stop_all()
            .map_err(|error| PluginError::other(error.to_string()))?;
        Ok(
            ActionResult::summary(format!("stopped {stopped} player(s)")).result(json!({
                "stopped": stopped,
            })),
        )
    }

    fn engine_state(&self) -> PluginResult<EngineState> {
        Ok(self
            .state
            .lock()
            .map_err(|_| PluginError::other("engine state lock poisoned"))?
            .clone())
    }

    fn start_preparation(&mut self, provider: &str) -> PluginResult<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| PluginError::other("engine state lock poisoned"))?;
        if let Some(active) = state_provider(&state) {
            if active == provider {
                return Ok(());
            }
            return Err(PluginError::invalid_request(format!(
                "provider '{active}' is already active in this plugin process; restart the plugin to switch providers"
            )));
        }
        validate_provider(provider)?;
        let base_model_dir = self.data_dir()?.join("models");
        let model_dir = if provider == reverb::PROVIDER_ID {
            base_model_dir.join("reverb-tts")
        } else {
            base_model_dir
        };
        let provider_owned = provider.to_owned();
        let worker_state = Arc::clone(&self.state);
        *state = EngineState::Downloading {
            provider: provider.to_owned(),
            progress: 0.0,
        };
        drop(state);
        let spawn_result = thread::Builder::new()
            .name(format!("tts-{provider}-preparation"))
            .spawn(move || {
                let progress_state = Arc::clone(&worker_state);
                let progress_provider = provider_owned.clone();
                let result = if provider_owned == reverb::PROVIDER_ID {
                    reverb::ensure_models(&model_dir, move |progress| {
                        if let Ok(mut state) = progress_state.lock() {
                            *state = if progress >= 1.0 {
                                EngineState::Loading {
                                    provider: progress_provider.clone(),
                                }
                            } else {
                                EngineState::Downloading {
                                    provider: progress_provider.clone(),
                                    progress,
                                }
                            };
                        }
                    })
                    .and_then(|_| ReverbEngine::load(&model_dir))
                    .map(|engine| LoadedEngine::Reverb(Arc::new(engine)))
                } else {
                    TtsEngine::prepare(&model_dir, move |progress| {
                        if let Ok(mut state) = progress_state.lock() {
                            *state = if progress >= 1.0 {
                                EngineState::Loading {
                                    provider: progress_provider.clone(),
                                }
                            } else {
                                EngineState::Downloading {
                                    provider: progress_provider.clone(),
                                    progress,
                                }
                            };
                        }
                    })
                    .map(|engine| LoadedEngine::Supertonic(Arc::new(engine)))
                };
                match result {
                    Ok(engine) => {
                        if let Ok(mut state) = worker_state.lock() {
                            *state = EngineState::Ready(engine);
                        }
                    }
                    Err(error) => {
                        set_preparation_failed(&worker_state, provider_owned, error.to_string())
                    }
                }
            });
        if let Err(error) = spawn_result {
            let message = format!("could not start model preparation worker: {error}");
            set_preparation_failed(self.state.as_ref(), provider.to_owned(), message.clone());
            return Err(PluginError::other(message));
        }
        Ok(())
    }
    fn data_dir(&self) -> PluginResult<PathBuf> {
        self.data_dir
            .clone()
            .ok_or_else(|| PluginError::other("plugin data directory is not initialized"))
    }
}

fn validate_provider(provider: &str) -> PluginResult<()> {
    match provider {
        "supertonic" | reverb::PROVIDER_ID => Ok(()),
        other => Err(PluginError::invalid_request(format!(
            "unsupported provider '{other}'; use supertonic or reverb-tts"
        ))),
    }
}

fn provider_name(config: &Map<String, Value>, default: &str) -> PluginResult<String> {
    let provider = optional_string(config, "provider").unwrap_or_else(|| default.to_owned());
    validate_provider(&provider)?;
    Ok(provider)
}

fn provider_models_cached(provider: &str, model_dir: &Path) -> bool {
    if provider == reverb::PROVIDER_ID {
        reverb::models_cached_complete(&model_dir.join("reverb-tts"))
    } else {
        engine::models_cached_complete(model_dir)
    }
}

fn set_preparation_failed(state: &Mutex<EngineState>, provider: String, error: String) {
    if let Ok(mut state) = state.lock() {
        *state = EngineState::Failed { provider, error };
    }
}

fn preparation_summary(state: &EngineState) -> String {
    match state {
        EngineState::Idle => "model preparation has not started".to_owned(),
        EngineState::Downloading { provider, progress } => format!(
            "downloading {provider} model ({progress:.0}%)",
            progress = progress * 100.0
        ),
        EngineState::Loading { provider } => format!("loading {provider} model"),
        EngineState::Ready(engine) => format!("{} model is ready", engine.provider_id()),
        EngineState::Failed { provider, error } => {
            format!("{provider} model preparation failed: {error}")
        }
    }
}

fn preparation_result(state: &EngineState) -> Value {
    json!({
        "provider": state_provider(state),
        "status": match state {
            EngineState::Idle => "idle",
            EngineState::Downloading { .. } => "downloading",
            EngineState::Loading { .. } => "loading",
            EngineState::Ready(_) => "ready",
            EngineState::Failed { .. } => "failed",
        },
        "progress": match state {
            EngineState::Downloading { progress, .. } => Some(*progress),
            EngineState::Ready(_) => Some(1.0),
            _ => None,
        },
        "error": match state {
            EngineState::Failed { error, .. } => Some(error.clone()),
            _ => None,
        },
    })
}

fn asr_preparation_summary(state: &AsrState) -> String {
    match state {
        AsrState::Idle => "ASR preparation has not started".to_owned(),
        AsrState::Downloading { progress } => format!(
            "downloading ASR model ({progress:.0}%)",
            progress = progress * 100.0
        ),
        AsrState::Loading => "loading ASR model".to_owned(),
        AsrState::Ready(_) => "ASR model is ready".to_owned(),
        AsrState::Failed(error) => format!("ASR preparation failed: {error}"),
    }
}

fn asr_preparation_result(state: &AsrState) -> Value {
    json!({
        "status": match state {
            AsrState::Idle => "idle",
            AsrState::Downloading { .. } => "downloading",
            AsrState::Loading => "loading",
            AsrState::Ready(_) => "ready",
            AsrState::Failed(_) => "failed",
        },
        "progress": match state {
            AsrState::Downloading { progress } => Some(*progress),
            AsrState::Ready(_) => Some(1.0),
            _ => None,
        },
        "error": match state {
            AsrState::Failed(error) => Some(error.clone()),
            _ => None,
        },
    })
}

fn render_templates(value: &mut Value, event: &Value) {
    match value {
        Value::String(text) if text.contains("{{") => *text = render_string(text, event),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| render_templates(item, event)),
        Value::Object(map) => map
            .values_mut()
            .for_each(|item| render_templates(item, event)),
        _ => {}
    }
}

fn render_string(source: &str, event: &Value) -> String {
    let mut output = String::new();
    let mut rest = source;
    while let Some(start) = rest.find("{{") {
        output.push_str(&rest[..start]);
        let expression = &rest[start + 2..];
        let Some(end) = expression.find("}}") else {
            output.push_str(&rest[start..]);
            return output;
        };
        if let Some(value) = read_event_path(event, expression[..end].trim()) {
            match value {
                Value::Null => {}
                Value::String(text) => output.push_str(text),
                other => output.push_str(&other.to_string()),
            }
        }
        rest = &expression[end + 2..];
    }
    output.push_str(rest);
    let mut end = (8 * 1024).min(output.len());
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output
}

fn read_event_path<'a>(event: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = event;
    for part in path.strip_prefix("event.").unwrap_or(path).split('.') {
        current = current.get(part)?;
    }
    Some(current)
}

fn strip_prefix(text: &str, prefix: Option<&str>) -> String {
    let Some(prefix) = prefix.map(str::trim).filter(|value| !value.is_empty()) else {
        return text.to_owned();
    };
    text.strip_prefix(prefix)
        .map(str::trim_start)
        .unwrap_or(text)
        .to_owned()
}

fn file_reference(config: &Map<String, Value>) -> Option<Value> {
    ["fileRef", "filePath", "file", "path"]
        .into_iter()
        .find_map(|key| config.get(key))
        .and_then(|value| (value.is_string() || value.is_object()).then(|| value.clone()))
}

fn required_string(config: &Map<String, Value>, key: &str) -> PluginResult<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| PluginError::invalid_request(format!("missing or empty {key}")))
}

fn optional_string(config: &Map<String, Value>, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn hash_file_hex(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Deterministic reference name keyed by input content and trim: retries of the
/// same conversion overwrite identical output, while replaced recordings get a
/// new file so saved speak configurations never silently change meaning.
fn reference_name(content_hash: &str, start: f64, duration: Option<f64>) -> String {
    let digest =
        Sha256::digest(format!("{content_hash}|{start}|{}", duration.unwrap_or(-1.0)).as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn quickstart_speak_config(
    reference_result: &Value,
    config: &Map<String, Value>,
) -> PluginResult<Map<String, Value>> {
    let mut speak_config = reference_result
        .get("speakConfig")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| PluginError::other("reference preparation did not return speakConfig"))?;
    let text = optional_string(config, "text")
        .unwrap_or_else(|| "Hello, this is my cloned voice test.".to_owned());
    speak_config.insert("text".to_owned(), Value::String(text));
    for key in ["inferenceSteps", "volume", "overlap", "seed"] {
        if let Some(value) = config.get(key) {
            speak_config.insert(key.to_owned(), value.clone());
        }
    }
    Ok(speak_config)
}

fn optional_bool(config: &Map<String, Value>, key: &str) -> Option<bool> {
    config.get(key).and_then(|value| match value {
        Value::Bool(value) => Some(*value),
        Value::String(value) => match value.as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        Value::Number(value) => value.as_u64().map(|value| value != 0),
        _ => None,
    })
}

fn optional_u64(config: &Map<String, Value>, key: &str) -> Option<u64> {
    config.get(key).and_then(|value| match value {
        Value::Number(value) => value.as_u64(),
        Value::String(value) => value.parse().ok(),
        _ => None,
    })
}

fn optional_f64(config: &Map<String, Value>, key: &str) -> Option<f64> {
    config.get(key).and_then(|value| match value {
        Value::Number(value) => value.as_f64(),
        Value::String(value) => value.parse().ok(),
        _ => None,
    })
}

fn optional_f32(config: &Map<String, Value>, key: &str) -> Option<f32> {
    config.get(key).and_then(|value| match value {
        Value::Number(value) => value.as_f64().map(|value| value as f32),
        Value::String(value) => value.parse().ok(),
        _ => None,
    })
}

fn write_wav(generated_dir: &Path, bytes: &[u8]) -> PluginResult<PathBuf> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = generated_dir.join(format!("{id}.wav"));
    let temporary = generated_dir.join(format!("{id}.wav.tmp"));
    fs::write(&temporary, bytes)
        .map_err(|error| PluginError::other(format!("could not write generated audio: {error}")))?;
    fs::rename(&temporary, &path).map_err(|error| {
        let _ = fs::remove_file(&temporary);
        PluginError::other(format!("could not finalize generated audio: {error}"))
    })?;
    Ok(path)
}

fn prune_generated(generated_dir: &Path) {
    let Ok(entries) = fs::read_dir(generated_dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut files = Vec::new();
    let mut total_bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("tmp") {
            let stale = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .map(|modified| {
                    now.duration_since(modified).unwrap_or_default() > GENERATED_MAX_AGE
                })
                .unwrap_or(false);
            if stale {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("wav") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(now);
        if now.duration_since(modified).unwrap_or_default() > GENERATED_MAX_AGE {
            let _ = fs::remove_file(&path);
            continue;
        }
        total_bytes += metadata.len();
        files.push((path, modified, metadata.len()));
    }
    if total_bytes <= GENERATED_MAX_BYTES {
        return;
    }
    files.sort_by_key(|(_, modified, _)| *modified);
    for (path, _, bytes) in files {
        if total_bytes <= GENERATED_MAX_BYTES {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total_bytes = total_bytes.saturating_sub(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_prefix_only_removes_a_matching_command() {
        assert_eq!(
            strip_prefix("!voice hello world", Some("!voice")),
            "hello world"
        );
        assert_eq!(strip_prefix("hello world", Some("!voice")), "hello world");
        assert_eq!(strip_prefix("!voice", Some("!voice")), "");
        assert_eq!(strip_prefix("!voice hello", Some("")), "!voice hello");
    }

    #[test]
    fn write_wav_finalizes_through_a_temporary_file() {
        let root = std::env::temp_dir().join(format!("tts-test-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&root).unwrap();
        let path = write_wav(&root, b"RIFFtest").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"RIFFtest");
        assert!(path.extension().is_some_and(|value| value == "wav"));
        assert!(fs::read_dir(&root)
            .unwrap()
            .flatten()
            .all(|entry| entry.path().extension().is_none_or(|value| value != "tmp")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn event_templates_render_before_speech_config_is_read() {
        let mut value = json!({"text":"{{ event.data.comment }}","voice":"F1"});
        render_templates(&mut value, &json!({"data":{"comment":"!voice hola"}}));
        assert_eq!(value["text"], "!voice hola");
        assert_eq!(value["voice"], "F1");
    }

    #[test]
    fn event_template_truncation_never_splits_unicode() {
        let mut value = json!({"text":"{{ event.data.comment }}"});
        render_templates(&mut value, &json!({"data":{"comment":"é".repeat(5000)}}));
        let text = value["text"].as_str().unwrap();
        assert!(text.len() <= 8 * 1024);
    }

    #[test]
    fn manifest_is_a_valid_cli_first_process_plugin() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
        let source = fs::read_to_string(path).unwrap();
        let manifest = tiktools_plugin_api::manifest::PluginManifest::from_json_str(&source)
            .unwrap_or_else(|error| panic!("manifest should parse: {error}"));

        assert_eq!(manifest.id, "tts");
        assert_eq!(manifest.schema_version, 3);
        assert_eq!(
            manifest.runtime,
            tiktools_plugin_api::manifest::PluginRuntimeKind::Process
        );
        assert_eq!(manifest.cli_commands.len(), 14);
        assert_eq!(
            manifest.capability_provider("audio.play"),
            Some("tts.audio-play")
        );
        assert_eq!(manifest.templates.len(), 1);
        assert!(manifest.http.is_none());
        assert!(!manifest
            .capabilities
            .iter()
            .any(|value| value == "http.request"));
        assert!(!manifest
            .permissions
            .iter()
            .any(|value| value == "network.bind"));
        assert!(!source.contains("serverUrl"));
        assert!(!source.contains("apiToken"));
    }

    #[test]
    fn quickstart_speak_config_merges_reference_and_user_overrides() {
        let reference = json!({
            "speakConfig": {
                "provider": "reverb-tts",
                "referenceAudio": "/tmp/ref.wav",
                "referenceTranscript": "hello world",
                "language": "en",
            }
        });
        let config: Map<String, Value> = serde_json::from_value(json!({
            "text": "custom test",
            "inferenceSteps": 4,
        }))
        .unwrap();
        let merged = quickstart_speak_config(&reference, &config).unwrap();
        assert_eq!(merged["text"], "custom test");
        assert_eq!(merged["inferenceSteps"], 4);
        assert_eq!(merged["referenceAudio"], "/tmp/ref.wav");
        assert_eq!(merged["provider"], "reverb-tts");
    }

    #[test]
    fn quickstart_speak_config_defaults_text_when_empty() {
        let reference = json!({"speakConfig": {"provider": "reverb-tts"}});
        let config = Map::new();
        let merged = quickstart_speak_config(&reference, &config).unwrap();
        assert_eq!(merged["text"], "Hello, this is my cloned voice test.");
    }

    #[test]
    fn quickstart_speak_config_errors_without_speak_config() {
        let err = quickstart_speak_config(&json!({}), &Map::new()).unwrap_err();
        assert!(err.to_string().contains("speakConfig"));
    }

    #[test]
    fn reference_name_is_stable_for_same_content_and_trim() {
        assert_eq!(
            reference_name("abc", 1.0, Some(6.0)),
            reference_name("abc", 1.0, Some(6.0))
        );
    }

    #[test]
    fn reference_name_changes_with_content_or_trim() {
        let base = reference_name("abc", 0.0, Some(6.0));
        assert_ne!(base, reference_name("def", 0.0, Some(6.0)));
        assert_ne!(base, reference_name("abc", 1.0, Some(6.0)));
        assert_ne!(base, reference_name("abc", 0.0, None));
    }

    #[test]
    fn shell_quote_escapes_apostrophes_for_bash() {
        assert_eq!(shell_quote("hello"), "'hello'");
        assert_eq!(shell_quote("don't stop"), "'don'\\''t stop'");
    }

    #[test]
    fn optional_bool_parses_bool_string_and_number() {
        let config: Map<String, Value> = serde_json::from_value(json!({
            "a": true, "b": "false", "c": 1,
        }))
        .unwrap();
        assert_eq!(optional_bool(&config, "a"), Some(true));
        assert_eq!(optional_bool(&config, "b"), Some(false));
        assert_eq!(optional_bool(&config, "c"), Some(true));
        assert_eq!(optional_bool(&config, "missing"), None);
    }
}

tiktools_process_plugin!(LocalTtsPlugin);
