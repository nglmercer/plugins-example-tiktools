# Voice Activity Detector

Cross-platform microphone voice activity detection for TikTools, designed as an
agnostic companion to any audio or TTS plugin.

The plugin captures the default microphone through the same rodio/cpal stack
used for playback (WASAPI on Windows, ALSA on Linux, CoreAudio on macOS) and
detects speech with an adaptive noise floor:

- sustained speech emits `vad.speech-started`;
- sustained silence afterwards emits `vad.speech-ended`;
- constant background noise adapts the floor and stops triggering on its own;
- short noise bursts below the attack time never start a speech episode.

The plugin is deliberately decoupled: it knows nothing about TTS or playback.
Consumers wire the events to any action through normal TikTools automations.

## CLI flow

```bash
tiktools plugin enable vad
tiktools plugin start vad
tiktools plugin vad start --live
tiktools plugin vad status --live
tiktools plugin vad stop --live
```

`status` reports `speaking`, the adapted `noiseFloor` and the last window RMS,
which is convenient for tuning `sensitivity` (0.0-1.0, default 0.5).

## Pausing TTS while you speak

Two bundled templates wire the events to the `tts` plugin when both are
installed:

- **Pause TTS while you speak** — `vad.speech-started` → `tts.audio-pause`;
- **Resume TTS on silence** — `vad.speech-ended` → `tts.audio-resume`.

Any other present or future audio plugin can be controlled the same way by
pointing an automation at its own pause/resume actions; the VAD plugin does
not need to know it exists.

## Notes and limitations

- The detector is energy-based with an adaptive noise floor, not a neural VAD.
  It handles constant noise (fans, room tone) well, but loud transient noise
  during a silent passage can start a short speech episode. The hangover
  (500 ms) and attack (120 ms) constants favor fewer interruptions over faster
  cutoffs.
- Microphone permission is OS-mediated: on first use the operating system may
  ask the host application for microphone access.
- Input capture uses the default input device. Device selection can be added
  later without changing the event contract.
