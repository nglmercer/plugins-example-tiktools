#![forbid(unsafe_code)]
// Release plugin executables must not allocate a console on Windows; the
// host launches them with CREATE_NO_WINDOW and talks over piped stdio.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

//! Cross-platform voice activity detector. Captures the default microphone
//! through rodio (cpal: WASAPI/ALSA/CoreAudio), tracks an adaptive noise
//! floor, and emits `vad.speech-started` / `vad.speech-ended` events through
//! the process-plugin poll protocol. The plugin knows nothing about any TTS
//! or audio player: consumers wire the events to whatever actions they want
//! through normal TikTools automations.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    thread,
};

use rodio::{microphone::MicrophoneBuilder, Source};
use serde_json::{json, Map, Value};
use tiktools_plugin_sdk::prelude::*;

const WINDOW_MS: u64 = 30;

/// Pure voice-activity state machine driven by windowed RMS values, so the
/// logic is fully testable without audio hardware.
pub struct Vad {
    /// RMS must exceed `noise_floor * speech_factor` to count as speech.
    speech_factor: f32,
    /// Sustained speech milliseconds before `speech-started` fires.
    attack_ms: u64,
    /// Silence milliseconds before `speech-ended` fires.
    hangover_ms: u64,
    /// Noise floor adaptation speed while the window is not speech.
    floor_alpha: f32,
    noise_floor: f32,
    speaking: bool,
    attack_history: std::collections::VecDeque<bool>,
    below_since: Option<u64>,
    episode_min_rms: f32,
    episode_max_rms: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VadTransition {
    SpeechStarted,
    SpeechEnded,
}

impl Vad {
    fn new(sensitivity: f32) -> Self {
        // sensitivity 0.0..=1.0: higher means softer speech still triggers.
        let sensitivity = sensitivity.clamp(0.0, 1.0);
        Self {
            speech_factor: 3.5 - 2.0 * sensitivity,
            attack_ms: 120,
            hangover_ms: 500,
            floor_alpha: 0.05,
            noise_floor: 0.005,
            speaking: false,
            attack_history: std::collections::VecDeque::new(),
            below_since: None,
            episode_min_rms: f32::MAX,
            episode_max_rms: 0.0,
        }
    }

    fn feed(&mut self, rms: f32, now_ms: u64) -> Option<VadTransition> {
        let threshold = (self.noise_floor * self.speech_factor).max(0.0015);
        let above = rms > threshold;
        if !above && !self.speaking {
            // Adapt the floor only towards windows that are clearly not speech,
            // so constant background noise stops triggering on its own.
            self.noise_floor = self.noise_floor * (1.0 - self.floor_alpha) + rms * self.floor_alpha;
        }
        let mut transition = None;
        if self.speaking {
            // While speaking, adapt the floor slowly towards the quietest level
            // seen in this episode — but only while the episode level is stable.
            // Constant noise has almost no dynamic range, so its floor rises
            // until the noise is no longer above the threshold and the episode
            // ends instead of pausing audio forever. Fluctuating speech spans a
            // wide range, skips adaptation entirely, and therefore never ends
            // early while the person is still talking.
            self.episode_min_rms = self.episode_min_rms.min(rms);
            self.episode_max_rms = self.episode_max_rms.max(rms);
            let stable_level = self.episode_max_rms < self.episode_min_rms * 3.0;
            if stable_level && self.episode_min_rms > self.noise_floor {
                const SPEECH_UP_ALPHA: f32 = 0.01;
                self.noise_floor += (self.episode_min_rms - self.noise_floor) * SPEECH_UP_ALPHA;
            }
        }
        // Density-based attack over the last 10 windows (300ms): speech needs
        // both enough loud time and enough density, so staccato clicks spaced
        // by silence never chain into a false start while continuous speech —
        // micro-gaps included — still triggers fast.
        const ATTACK_HISTORY: usize = 10;
        self.attack_history.push_back(above);
        if self.attack_history.len() > ATTACK_HISTORY {
            self.attack_history.pop_front();
        }
        let loud_windows = self.attack_history.iter().filter(|above| **above).count();
        let dense_enough = loud_windows * 2 >= self.attack_history.len();
        if above {
            self.below_since = None;
            if !self.speaking
                && loud_windows * WINDOW_MS as usize >= self.attack_ms as usize
                && dense_enough
            {
                self.speaking = true;
                self.episode_min_rms = rms;
                self.episode_max_rms = rms;
                transition = Some(VadTransition::SpeechStarted);
            }
        } else if self.speaking {
            let since = *self.below_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.hangover_ms {
                self.speaking = false;
                self.episode_min_rms = f32::MAX;
                self.episode_max_rms = 0.0;
                transition = Some(VadTransition::SpeechEnded);
            }
        }
        transition
    }
}

#[derive(Default)]
struct Shared {
    speaking: bool,
    running: bool,
    stop_requested: bool,
    noise_floor: f32,
    last_rms: f32,
    error: Option<String>,
    pending: VecDeque<VadTransition>,
}

#[derive(Default)]
struct VadPlugin {
    shared: Arc<Mutex<Shared>>,
}

impl VadPlugin {
    fn shared(&self) -> PluginResult<std::sync::MutexGuard<'_, Shared>> {
        self.shared
            .lock()
            .map_err(|_| PluginError::other("VAD state lock poisoned"))
    }

    fn start(&mut self, config: &Map<String, Value>) -> PluginResult<ActionResult> {
        {
            let shared = self.shared()?;
            if shared.running {
                return Ok(
                    ActionResult::summary("VAD is already running").result(json!({
                        "running": true,
                        "speaking": shared.speaking,
                    })),
                );
            }
        }
        let sensitivity = config
            .get("sensitivity")
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str()?.parse::<f64>().ok())
            })
            .unwrap_or(0.5) as f32;
        let device = match MicrophoneBuilder::new().default_device() {
            Ok(device) => device,
            Err(error) => {
                return Err(PluginError::other(format!(
                    "could not open the default audio input device: {error}"
                )));
            }
        };
        let mic = match device.default_config() {
            Ok(builder) => match builder.open_stream() {
                Ok(mic) => mic,
                Err(error) => {
                    return Err(PluginError::other(format!(
                        "could not start microphone capture: {error}"
                    )));
                }
            },
            Err(error) => {
                return Err(PluginError::other(format!(
                    "could not configure microphone capture: {error}"
                )));
            }
        };
        {
            let mut shared = self.shared()?;
            shared.running = true;
            shared.stop_requested = false;
            shared.error = None;
        }
        let worker_state = Arc::clone(&self.shared);
        thread::Builder::new()
            .name("vad-capture".to_owned())
            .spawn(move || capture_loop(mic, sensitivity, worker_state))
            .map_err(|error| {
                PluginError::other(format!("could not start capture worker: {error}"))
            })?;
        Ok(
            ActionResult::summary("voice activity detection started").result(json!({
                "running": true,
                "sensitivity": sensitivity,
            })),
        )
    }

    fn stop(&mut self) -> PluginResult<ActionResult> {
        let mut shared = self.shared()?;
        shared.stop_requested = true;
        if shared.speaking {
            // Consumers may have paused audio on speech-started; never leave
            // them paused because the end event never arrived.
            shared.pending.push_back(VadTransition::SpeechEnded);
        }
        shared.speaking = false;
        Ok(
            ActionResult::summary("voice activity detection stopping").result(json!({
                "running": false,
            })),
        )
    }

    fn status(&mut self) -> PluginResult<ActionResult> {
        let shared = self.shared()?;
        Ok(ActionResult::summary(if shared.running {
            "VAD is running"
        } else {
            "VAD is stopped"
        })
        .result(json!({
            "running": shared.running,
            "speaking": shared.speaking,
            "noiseFloor": shared.noise_floor,
            "lastRms": shared.last_rms,
            "error": shared.error,
        })))
    }
}

fn window_samples(sample_rate: usize, channels: usize, window_ms: u64) -> usize {
    (sample_rate * channels * window_ms as usize / 1000).max(1)
}

fn capture_loop(mut mic: impl Source<Item = f32>, sensitivity: f32, shared: Arc<Mutex<Shared>>) {
    let channels = usize::from(mic.channels().get().max(1));
    let sample_rate = mic.sample_rate().get().max(1) as usize;
    let window_samples = window_samples(sample_rate, channels, WINDOW_MS);
    let mut vad = Vad::new(sensitivity);
    let mut now_ms = 0_u64;
    loop {
        if shared
            .lock()
            .map(|state| state.stop_requested)
            .unwrap_or(true)
        {
            break;
        }
        let mut sum_squares = 0.0_f64;
        let mut count = 0_usize;
        for sample in mic.by_ref().take(window_samples) {
            sum_squares += f64::from(sample) * f64::from(sample);
            count += 1;
        }
        if count == 0 {
            // The capture stream ended (device unplugged or error).
            if let Ok(mut state) = shared.lock() {
                state.running = false;
                state.error = Some("microphone capture stream ended".to_owned());
            }
            return;
        }
        let rms = (sum_squares / count as f64).sqrt() as f32;
        now_ms += WINDOW_MS;
        let transition = vad.feed(rms, now_ms);
        if let Ok(mut state) = shared.lock() {
            state.noise_floor = vad.noise_floor;
            state.last_rms = rms;
            state.speaking = vad.speaking;
            if let Some(transition) = transition {
                state.pending.push_back(transition);
            }
        }
    }
    if let Ok(mut state) = shared.lock() {
        if state.speaking {
            state.pending.push_back(VadTransition::SpeechEnded);
        }
        state.running = false;
        state.speaking = false;
    }
}

impl Plugin for VadPlugin {
    fn action(&mut self, _context: &PluginContext, call: ActionCall) -> PluginResult<ActionResult> {
        match call.action_type() {
            Some("vad.start") => self.start(call.config()),
            Some("vad.stop") => self.stop(),
            Some("vad.status") => self.status(),
            Some(action) => Err(PluginError::unsupported(action)),
            None => Err(PluginError::invalid_request("action has no typeId")),
        }
    }

    fn poll(&mut self, _context: &PluginContext) -> PluginResult<PollResult> {
        let mut result = PollResult::default();
        let mut shared = self.shared()?;
        while let Some(transition) = shared.pending.pop_front() {
            let (event_type, speaking) = match transition {
                VadTransition::SpeechStarted => ("vad.speech-started", true),
                VadTransition::SpeechEnded => ("vad.speech-ended", false),
            };
            result = result.event(PluginEvent::new(
                event_type,
                json!({
                    "speaking": speaking,
                    "noiseFloor": shared.noise_floor,
                }),
            )?);
        }
        Ok(result)
    }

    fn shutdown(&mut self, _context: &PluginContext) -> PluginResult<()> {
        if let Ok(mut shared) = self.shared.lock() {
            shared.stop_requested = true;
        }
        Ok(())
    }
}

tiktools_process_plugin!(VadPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staccato_clicks_never_start_speech() {
        // Regression: keyboard clicks 30ms long separated by 90ms of silence
        // must not chain into a false voice detection.
        let mut vad = Vad::new(0.5);
        let mut transitions = 0;
        let mut now = 0u64;
        for _ in 0..50 {
            // one loud click window, then three silent windows (90ms gap)
            if vad.feed(0.05, now).is_some() {
                transitions += 1;
            }
            now += WINDOW_MS;
            for _ in 0..3 {
                if vad.feed(0.0005, now).is_some() {
                    transitions += 1;
                }
                now += WINDOW_MS;
            }
        }
        assert_eq!(transitions, 0);
        assert!(!vad.speaking);
    }

    #[test]
    fn window_samples_converts_milliseconds_to_samples() {
        assert_eq!(window_samples(48_000, 1, WINDOW_MS), 1_440);
        assert_eq!(window_samples(16_000, 2, WINDOW_MS), 960);
    }

    #[test]
    fn silence_never_triggers_speech() {
        let mut vad = Vad::new(0.5);
        for index in 0..100 {
            assert_eq!(vad.feed(0.0001, index * WINDOW_MS), None);
        }
        assert!(!vad.speaking);
    }

    #[test]
    fn constant_noise_adapts_and_stops_triggering() {
        let mut vad = Vad::new(0.5);
        let mut transitions = 0;
        // A constant noise floor slightly above the initial floor can trigger
        // once, but the adaptive floor must catch up and end the episode.
        for index in 0..400 {
            if vad.feed(0.008, index * WINDOW_MS).is_some() {
                transitions += 1;
            }
        }
        assert!(transitions <= 2, "noise kept retriggering: {transitions}");
        assert!(!vad.speaking, "constant noise must not hold speech state");
    }

    #[test]
    fn constant_noise_episode_ends_in_bounded_time() {
        let mut vad = Vad::new(0.5);
        // Worst case: noise starts suddenly well above the threshold, so the
        // detector legitimately starts an episode. The floor must then rise
        // and close it instead of pausing audio forever.
        let mut ended_at = None;
        for index in 0..700 {
            let now = index * WINDOW_MS;
            if vad.feed(0.05, now) == Some(VadTransition::SpeechEnded) {
                ended_at = Some(now);
                break;
            }
        }
        let ended_at = ended_at.expect("constant noise must end the episode");
        assert!(
            ended_at < 20_000,
            "noise episode took too long to end: {ended_at}ms"
        );
    }

    #[test]
    fn fluctuating_speech_does_not_adapt_away() {
        let mut vad = Vad::new(0.5);
        for index in 0..50 {
            vad.feed(0.001, index * WINDOW_MS);
        }
        // Speech with natural gaps: loud windows alternating with quiet ones
        // for 30 seconds must stay detected, because the episode minimum keeps
        // the floor low.
        let mut started = false;
        for index in 0..1000 {
            let now = 2000 + index * WINDOW_MS;
            let rms = if index % 4 == 0 { 0.002 } else { 0.05 };
            if vad.feed(rms, now) == Some(VadTransition::SpeechStarted) {
                started = true;
            }
        }
        assert!(started);
        assert!(vad.speaking, "fluctuating speech adapted away");
    }

    #[test]
    fn sustained_speech_starts_and_silence_ends() {
        let mut vad = Vad::new(0.5);
        // Adapt the floor to a quiet room first.
        for index in 0..50 {
            vad.feed(0.001, index * WINDOW_MS);
        }
        let mut started = None;
        let mut ended = None;
        // Loud speech for one second starting at t=2000ms.
        for step in 0..34 {
            let now = 2000 + step * WINDOW_MS;
            if vad.feed(0.05, now) == Some(VadTransition::SpeechStarted) {
                started = Some(now);
            }
        }
        assert!(started.is_some(), "speech start should fire");
        // Short pauses inside the hangover window must not end speech.
        for step in 0..8 {
            assert_eq!(vad.feed(0.0005, 3100 + step * WINDOW_MS), None);
        }
        assert!(vad.speaking);
        // Sustained silence ends the episode.
        for step in 0..30 {
            if vad.feed(0.0005, 3400 + step * WINDOW_MS) == Some(VadTransition::SpeechEnded) {
                ended = Some(3400 + step * WINDOW_MS);
            }
        }
        assert!(ended.is_some(), "speech end should fire");
        assert!(!vad.speaking);
    }

    #[test]
    fn brief_noise_burst_does_not_start_speech() {
        let mut vad = Vad::new(0.5);
        for index in 0..50 {
            vad.feed(0.001, index * WINDOW_MS);
        }
        // One 30ms burst is shorter than the attack time.
        assert_eq!(vad.feed(0.06, 2000), None);
        for index in 0..20 {
            assert_eq!(vad.feed(0.001, 2030 + index * WINDOW_MS), None);
        }
        assert!(!vad.speaking);
    }

    #[test]
    fn manifest_is_valid_and_cli_first() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("plugin.json");
        let source = std::fs::read_to_string(path).unwrap();
        let manifest = tiktools_plugin_api::manifest::PluginManifest::from_json_str(&source)
            .unwrap_or_else(|error| panic!("manifest should parse: {error}"));
        assert_eq!(manifest.id, "vad");
        assert_eq!(manifest.cli_commands.len(), 3);
        assert!(source.contains("vad.speech-started"));
    }
}
