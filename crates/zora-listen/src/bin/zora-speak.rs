//! Offline neural text-to-speech (`zora-speak`) using sherpa-onnx Kokoro int8 and cpal playback.
//! Reads UTF-8 text from stdin, synthesizes locally, and plays through the default audio output.
//! `zora-speak setup` downloads and verifies the Kokoro int8 model and English lexicon.

#[cfg(any(target_os = "linux", windows))]
mod imp {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, SampleFormat, SizedSample};
    use sha2::{Digest, Sha256};
    use sherpa_onnx::{
        GenerationConfig, OfflineTts, OfflineTtsConfig, OfflineTtsKokoroModelConfig,
        OfflineTtsModelConfig,
    };
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    pub const MODEL: &str = "kokoro-int8-en-v0_19";
    const ARCHIVE_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-int8-en-v0_19.tar.bz2";
    const ARCHIVE_SHA256: &str = "c9f0dd393615805b0bab050c340834d5e684e732aec91c0e860cd30e982c08bd";
    const LEXICON_URL: &str =
        "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/lexicon-en-us.txt";
    const LEXICON_SHA256: &str = "8b67ae549a465eee78f92ecb74644ad90c3c58ce65f19c68baf85878a10ef73a";
    const MODEL_FILES: [&str; 3] = ["model.int8.onnx", "voices.bin", "tokens.txt"];
    const LEXICON_FILE: &str = "lexicon-en-us.txt";

    pub fn model_dir() -> PathBuf {
        if let Some(p) = std::env::var_os("ZORA_TTS_MODEL")
            && !p.is_empty()
        {
            return PathBuf::from(p);
        }
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".local/share"))
            .join("zora/models");
        #[cfg(windows)]
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join("AppData").join("Local"))
            .join("Zora")
            .join("models");
        base.join(MODEL)
    }

    fn home() -> PathBuf {
        #[cfg(windows)]
        if let Some(p) = std::env::var_os("USERPROFILE") {
            return PathBuf::from(p);
        }
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn ready(dir: &Path) -> bool {
        MODEL_FILES
            .iter()
            .chain(std::iter::once(&LEXICON_FILE))
            .all(|f| dir.join(f).is_file())
    }

    fn sha256_file(path: &Path) -> Result<String, String> {
        let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut h = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
    }

    fn download(url: &str, dest: &Path, expected_sha256: &str) -> Result<(), String> {
        let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
        let status = Command::new(curl)
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(dest)
            .arg(url)
            .status()
            .map_err(|e| format!("cannot run {curl}: {e}"))?;
        if !status.success() {
            return Err(format!("download failed for {url} ({status})"));
        }
        let got = sha256_file(dest)?;
        if got != expected_sha256 {
            return Err(format!(
                "SHA-256 mismatch for {}: expected {expected_sha256}, got {got}",
                dest.display()
            ));
        }
        Ok(())
    }

    pub fn setup(force: bool) -> Result<(), String> {
        let dest = model_dir();
        if !force && ready(&dest) {
            println!("TTS model already installed at {}", dest.display());
            return Ok(());
        }
        let parent = dest
            .parent()
            .ok_or_else(|| format!("invalid model path: {}", dest.display()))?;
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

        let tmp = parent.join(format!(".{MODEL}.setup.{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;

        let res = (|| -> Result<(), String> {
            let archive = tmp.join(format!("{MODEL}.tar.bz2"));
            let lexicon = tmp.join(LEXICON_FILE);
            eprintln!("Downloading {MODEL} (~99 MB)...");
            download(ARCHIVE_URL, &archive, ARCHIVE_SHA256)?;
            eprintln!("Downloading {LEXICON_FILE} (~6 MB)...");
            download(LEXICON_URL, &lexicon, LEXICON_SHA256)?;

            let tar = if cfg!(windows) { "tar.exe" } else { "tar" };
            let mut cmd = Command::new(tar);
            cmd.arg("-xjf").arg(&archive).arg("-C").arg(&tmp);
            for f in MODEL_FILES {
                cmd.arg(format!("{MODEL}/{f}"));
            }
            let status = cmd.status().map_err(|e| format!("cannot run {tar}: {e}"))?;
            if !status.success() {
                return Err(format!("failed to extract {MODEL} ({status})"));
            }

            let extracted = tmp.join(MODEL);
            std::fs::rename(&lexicon, extracted.join(LEXICON_FILE))
                .map_err(|e| format!("cannot place {LEXICON_FILE}: {e}"))?;
            if !ready(&extracted) {
                return Err("extracted archive is missing required model files".into());
            }

            if dest.exists() {
                std::fs::remove_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            }
            std::fs::rename(&extracted, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
            Ok(())
        })();

        let _ = std::fs::remove_dir_all(&tmp);
        res?;
        println!("Installed TTS model at {}", dest.display());
        Ok(())
    }

    fn resample_linear(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
        if samples.is_empty() || from_rate == to_rate || from_rate == 0 || to_rate == 0 {
            return samples.to_vec();
        }
        let ratio = from_rate as f64 / to_rate as f64;
        let out_len = ((samples.len() as f64) / ratio).ceil() as usize;
        let mut out = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let pos = i as f64 * ratio;
            let idx = pos.floor() as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples[idx.min(samples.len() - 1)];
            let b = samples[(idx + 1).min(samples.len() - 1)];
            out.push(a + (b - a) * frac);
        }
        out
    }

    fn play_stream<T>(
        device: &cpal::Device,
        config: &cpal::StreamConfig,
        mono: Vec<f32>,
    ) -> Result<(), String>
    where
        T: SizedSample + FromSample<f32> + Send + 'static,
    {
        let channels = config.channels.max(1) as usize;
        let total = mono.len();
        let done = Arc::new(AtomicBool::new(false));
        let errored = Arc::new(AtomicBool::new(false));
        let done_cb = done.clone();
        let done_err = done.clone();
        let err_cb = errored.clone();
        let mut pos = 0usize;
        let mut lead_frames = 0usize;
        let mut tail_frames = 0usize;
        // Pad ~250 ms of leading silence so PipeWire/USB/Bluetooth sinks wake up before the first syllable,
        // and ~150 ms of trailing silence after the last sample so the audio server drains cleanly.
        let preroll_frames = (config.sample_rate as usize * 25) / 100;
        let drain_frames = (config.sample_rate as usize * 15) / 100;

        let stream = device
            .build_output_stream(
                *config,
                move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                    for frame in data.chunks_mut(channels) {
                        let s = if lead_frames < preroll_frames {
                            lead_frames += 1;
                            0.0
                        } else if pos < total {
                            let v = mono[pos].clamp(-1.0, 1.0);
                            pos += 1;
                            v
                        } else {
                            tail_frames += 1;
                            if tail_frames >= drain_frames {
                                done_cb.store(true, Ordering::Release);
                            }
                            0.0
                        };
                        let sample = T::from_sample(s);
                        for ch in frame.iter_mut() {
                            *ch = sample;
                        }
                    }
                },
                move |err| {
                    eprintln!("zora-speak: audio output error: {err}");
                    err_cb.store(true, Ordering::Release);
                    done_err.store(true, Ordering::Release);
                },
                None,
            )
            .map_err(|e| format!("cannot open audio output stream: {e}"))?;

        stream
            .play()
            .map_err(|e| format!("cannot start audio output: {e}"))?;
        while !done.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(stream);
        if errored.load(Ordering::Acquire) {
            return Err("audio output stream failed".into());
        }
        Ok(())
    }

    fn play_audio(samples: &[f32], sample_rate: u32) -> Result<(), String> {
        if samples.is_empty() {
            return Ok(());
        }
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or("no default audio output device")?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("cannot query default audio output: {e}"))?;
        let config = supported.config();
        let mono = resample_linear(samples, sample_rate, config.sample_rate);
        match supported.sample_format() {
            SampleFormat::F32 => play_stream::<f32>(&device, &config, mono),
            SampleFormat::I16 => play_stream::<i16>(&device, &config, mono),
            SampleFormat::U16 => play_stream::<u16>(&device, &config, mono),
            SampleFormat::I32 => play_stream::<i32>(&device, &config, mono),
            other => Err(format!("unsupported audio output format: {other:?}")),
        }
    }

    /// Max text length eligible for the static cue WAV cache (keeps cache small and focused on fixed cues).
    const CACHE_MAX_CHARS: usize = 80;

    fn cache_dir() -> PathBuf {
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".cache"))
            .join("zora/tts");
        #[cfg(windows)]
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join("AppData").join("Local"))
            .join("Zora")
            .join("cache")
            .join("tts");
        base
    }

    fn cache_key(dir: &Path, sid: i32, speed: f32, text: &str) -> String {
        let mut h = Sha256::new();
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        h.update(canonical.to_string_lossy().as_bytes());
        h.update(b"\0");
        for f in ["model.int8.onnx", "voices.bin", LEXICON_FILE] {
            if let Ok(meta) = std::fs::metadata(dir.join(f)) {
                h.update(f.as_bytes());
                h.update(meta.len().to_le_bytes());
                if let Ok(mtime) = meta.modified()
                    && let Ok(dur) = mtime.duration_since(std::time::UNIX_EPOCH)
                {
                    h.update(dur.as_secs().to_le_bytes());
                }
            }
        }
        h.update(sid.to_le_bytes());
        h.update(speed.to_bits().to_le_bytes());
        h.update(b"\0");
        h.update(text.as_bytes());
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn encode_wav_pcm16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn decode_wav_pcm16(bytes: &[u8]) -> Option<(Vec<f32>, u32)> {
        if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return None;
        }
        let channels = u16::from_le_bytes([bytes[22], bytes[23]]);
        let sample_rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
        let bits = u16::from_le_bytes([bytes[34], bytes[35]]);
        if channels != 1 || bits != 16 || sample_rate == 0 || &bytes[36..40] != b"data" {
            return None;
        }
        let data_len = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]) as usize;
        let pcm = bytes.get(44..44 + data_len)?;
        let samples = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c) as f32 / i16::MAX as f32)
            .collect();
        Some((samples, sample_rate))
    }

    fn write_cache_atomic(path: &Path, data: &[u8]) {
        use std::io::Write;
        let Some(parent) = path.parent() else {
            return;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            if std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .is_err()
            {
                return;
            }
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            let ok = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
                .and_then(|mut f| f.write_all(data))
                .is_ok();
            if ok {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        #[cfg(not(unix))]
        {
            if std::fs::create_dir_all(parent).is_err() {
                return;
            }
            let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
            if std::fs::write(&tmp, data).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            } else {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    pub fn speak(text: &str, sid: i32, speed: f32, wav_out: Option<&str>) -> Result<(), String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        let dir = model_dir();
        if !ready(&dir) {
            return Err(format!(
                "TTS model not found at {}; run `zora-speak setup`",
                dir.display()
            ));
        }
        // Only read/write the static cue WAV cache when explicitly opted in by the caller (`ZORA_TTS_CACHE=1`),
        // so private talk answers and dynamic job results are never written to disk.
        let use_cache = std::env::var_os("ZORA_TTS_CACHE").is_some_and(|v| v == "1");
        let cache_path =
            if use_cache && wav_out.is_none() && text.chars().count() <= CACHE_MAX_CHARS {
                Some(cache_dir().join(format!("{}.wav", cache_key(&dir, sid, speed, text))))
            } else {
                None
            };
        if let Some(ref p) = cache_path
            && let Ok(bytes) = std::fs::read(p)
            && let Some((samples, rate)) = decode_wav_pcm16(&bytes)
        {
            return play_audio(&samples, rate);
        }

        let config = OfflineTtsConfig {
            model: OfflineTtsModelConfig {
                kokoro: OfflineTtsKokoroModelConfig {
                    model: Some(dir.join("model.int8.onnx").to_string_lossy().into_owned()),
                    voices: Some(dir.join("voices.bin").to_string_lossy().into_owned()),
                    tokens: Some(dir.join("tokens.txt").to_string_lossy().into_owned()),
                    lexicon: Some(dir.join(LEXICON_FILE).to_string_lossy().into_owned()),
                    ..Default::default()
                },
                num_threads: 2,
                ..Default::default()
            },
            ..Default::default()
        };
        let tts = OfflineTts::create(&config)
            .ok_or_else(|| format!("failed to load Kokoro TTS model from {}", dir.display()))?;
        let gen_cfg = GenerationConfig {
            sid,
            speed,
            ..Default::default()
        };
        let audio = tts
            .generate_with_config(text, &gen_cfg, None::<fn(&[f32], f32) -> bool>)
            .ok_or("TTS synthesis produced no audio")?;
        let rate = audio.sample_rate().max(1) as u32;
        if let Some(path) = wav_out {
            if !audio.save(path) {
                return Err(format!("failed to write WAV to {path}"));
            }
            return Ok(());
        }
        if let Some(ref p) = cache_path {
            write_cache_atomic(p, &encode_wav_pcm16(audio.samples(), rate));
        }
        // On a cache miss, synthesis may have taken >1s: re-check active playback right before opening CPAL
        // so we never interrupt music/calls that started while synthesizing.
        if std::env::var_os("ZORA_SKIP_IF_PLAYING").is_some_and(|v| v == "1")
            && playback_active_via_platform()
        {
            std::process::exit(75);
        }
        play_audio(audio.samples(), rate)
    }

    fn playback_active_via_platform() -> bool {
        let Some(platform) = std::env::var_os("ZORA_PLATFORM")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|p| {
                        p.with_file_name(format!("zora-platform{}", std::env::consts::EXE_SUFFIX))
                    })
                    .filter(|p| p.is_file())
            })
        else {
            return false;
        };
        Command::new(platform)
            .arg("playing")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Synthesizes a short, warm harmonic bell chime in memory (zero ONNX load).
    fn synthesize_chime(name: &str) -> Result<(Vec<f32>, u32), String> {
        const RATE: u32 = 48_000;
        // (start_sec, freq_hz, decay_sec, gain)
        let notes: &[(f32, f32, f32, f32)] = match name {
            // Warm rising D major triad (D5 -> F#5 -> A5) — iconic Dawn acknowledgment.
            "dawn" => &[
                (0.00, 587.33, 0.24, 0.22),
                (0.065, 739.99, 0.26, 0.20),
                (0.130, 880.00, 0.34, 0.22),
            ],
            // Bright completion shimmer (D5 -> A5 -> D6).
            "clear" => &[
                (0.00, 587.33, 0.26, 0.20),
                (0.075, 880.00, 0.30, 0.20),
                (0.150, 1174.66, 0.40, 0.18),
            ],
            // Soft descending dusk interval (A4 -> E4).
            "dusk" => &[(0.00, 440.00, 0.24, 0.20), (0.090, 329.63, 0.32, 0.20)],
            other => {
                return Err(format!(
                    "unknown chime '{other}' (expected dawn, clear, or dusk)"
                ));
            }
        };
        let dur_sec: f32 = notes
            .iter()
            .map(|(s, _, d, _)| s + d * 2.5)
            .fold(0.45_f32, f32::max);
        let len = (dur_sec * RATE as f32) as usize;
        let mut samples = vec![0.0_f32; len];
        for &(start_s, freq, decay_s, gain) in notes {
            let start_i = (start_s * RATE as f32) as usize;
            let note_len = ((decay_s * 2.5) * RATE as f32) as usize;
            for j in 0..note_len {
                let idx = start_i + j;
                if idx >= len {
                    break;
                }
                let t = j as f32 / RATE as f32;
                let attack = (t / 0.008).min(1.0);
                let env = attack * (-t / (decay_s * 0.55)).exp();
                let w = 2.0 * std::f32::consts::PI * freq * t;
                // Fundamental + gentle 2nd & 3rd bell partials for warmth.
                let tone = w.sin() + 0.22 * (2.0 * w).sin() + 0.06 * (3.0 * w).sin();
                samples[idx] += tone * env * gain;
            }
        }
        Ok((samples, RATE))
    }

    pub fn play_chime(name: &str) -> Result<(), String> {
        let (samples, rate) = synthesize_chime(name)?;
        play_audio(&samples, rate)
    }

    pub fn run() -> Result<(), String> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut sid = 0i32;
        let mut speed = 1.0f32;
        let mut wav_out: Option<String> = None;
        let mut chime: Option<String> = None;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "setup" => {
                    let force = args.get(i + 1).is_some_and(|a| a == "--force");
                    return setup(force);
                }
                "ready" => {
                    if ready(&model_dir()) {
                        return Ok(());
                    }
                    std::process::exit(1);
                }
                "--chime" => {
                    i += 1;
                    chime = Some(args.get(i).ok_or("--chime requires a name")?.clone());
                }
                "--sid" => {
                    i += 1;
                    sid = args
                        .get(i)
                        .ok_or("--sid requires a speaker id")?
                        .parse()
                        .map_err(|_| "invalid --sid")?;
                }
                "--speed" => {
                    i += 1;
                    speed = args
                        .get(i)
                        .ok_or("--speed requires a number")?
                        .parse::<f32>()
                        .map_err(|_| "invalid --speed")?
                        .clamp(0.5, 2.0);
                }
                "--wav" => {
                    i += 1;
                    wav_out = Some(args.get(i).ok_or("--wav requires a path")?.clone());
                }
                "-h" | "--help" => {
                    println!(
                        "Usage:\n  zora-speak [--sid N] [--speed F] [--wav PATH] < text\n  zora-speak --chime dawn|clear|dusk\n  zora-speak setup [--force]\n  zora-speak ready"
                    );
                    return Ok(());
                }
                other => return Err(format!("unknown argument: {other}")),
            }
            i += 1;
        }

        if let Some(name) = chime {
            return play_chime(&name);
        }

        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| format!("cannot read stdin: {e}"))?;
        speak(&text, sid, speed, wav_out.as_deref())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn resample_preserves_endpoints_and_length() {
            let input = vec![0.0, 0.5, 1.0, 0.5, 0.0];
            let same = resample_linear(&input, 24000, 24000);
            assert_eq!(same, input);
            let up = resample_linear(&input, 24000, 48000);
            assert_eq!(up.len(), 10);
            assert!((up[0] - 0.0).abs() < 1e-6);
            assert!((up[4] - 1.0).abs() < 1e-6);
        }

        #[test]
        fn ready_requires_all_four_files() {
            let dir = std::env::temp_dir().join(format!("zora-speak-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            assert!(!ready(&dir));
            for f in MODEL_FILES {
                std::fs::write(dir.join(f), b"x").unwrap();
            }
            assert!(!ready(&dir));
            std::fs::write(dir.join(LEXICON_FILE), b"x").unwrap();
            assert!(ready(&dir));
            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn wav_cache_round_trip() {
            let input = vec![-1.0, -0.5, 0.0, 0.5, 1.0];
            let wav = encode_wav_pcm16(&input, 24_000);
            let (decoded, rate) = decode_wav_pcm16(&wav).unwrap();
            assert_eq!(rate, 24_000);
            assert_eq!(decoded.len(), input.len());
            for (a, b) in input.iter().zip(decoded.iter()) {
                assert!((a - b).abs() < 1e-4, "{a} vs {b}");
            }
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
fn main() {
    if let Err(e) = imp::run() {
        eprintln!("zora-speak: {e}");
        std::process::exit(1);
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn main() {
    eprintln!("zora-speak is supported on Linux and Windows only");
    std::process::exit(1);
}
