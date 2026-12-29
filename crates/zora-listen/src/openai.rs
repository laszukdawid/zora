//! OpenAI-compatible HTTP speech-to-text backend (`POST /v1/audio/transcriptions`).
//!
//! Works with any server implementing the OpenAI Audio Transcriptions API — local servers such as
//! Voxtype (`http://127.0.0.1:8573/v1/audio/transcriptions`), whisper.cpp server, speaches, or
//! hosted endpoints. Captures 16 kHz mono audio in memory, segments utterances via energy VAD with
//! a short pre-roll, encodes WAV in memory, and sends it as `multipart/form-data`.

use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;
use zora_plugin::listen::{RATE, Recognizer, Utterance};

const FRAME_SAMPLES: usize = (RATE / 100) as usize; // 10 ms at 16 kHz (160 samples)
const PRE_ROLL_SAMPLES: usize = (RATE as usize * 6) / 10; // 600 ms pre-roll so soft starts aren't clipped
const TRAIL_SAMPLES: usize = (RATE as usize * 35) / 100; // keep 350 ms after last voice for soft endings
const MIN_VOICE_SAMPLES: u64 = (RATE as u64 * 2) / 10; // ignore < 200 ms pops/clicks

const DEFAULT_MODEL: &str = "whisper-1";
const DEFAULT_ENDPOINT_SECS: f64 = 1.0;
const DEFAULT_VAD_THRESHOLD: f32 = 0.008;
/// Once an utterance is active, quieter syllables down to `vad_threshold * SUSTAIN_RATIO` keep it open.
const VAD_SUSTAIN_RATIO: f32 = 0.5;
const DEFAULT_MAX_UTTERANCE_SECS: f64 = 30.0;
const DEFAULT_TIMEOUT_SECS: f64 = 15.0;

#[derive(Debug, Clone)]
pub struct OpenAiConfig {
    pub url: String,
    pub model: String,
    pub language: Option<String>,
    pub api_key: Option<String>,
    pub endpoint_samples: u64,
    pub vad_threshold: f32,
    pub max_utterance_samples: usize,
    pub timeout: Duration,
}

impl OpenAiConfig {
    pub fn from_value(cfg: &Value) -> Result<Self, String> {
        let raw_url = cfg["url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("openai backend requires \"url\" in plugins.listen.config")?;
        if !raw_url.starts_with("http://") && !raw_url.starts_with("https://") {
            return Err(format!(
                "openai backend url must start with http:// or https:// (got {raw_url:?})"
            ));
        }
        let trimmed = raw_url.trim_end_matches('/');
        let url = if trimmed.ends_with("/v1") {
            format!("{trimmed}/audio/transcriptions")
        } else {
            raw_url.to_string()
        };

        let model = cfg["model"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MODEL)
            .to_string();

        let language = cfg["language"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let api_key = load_api_key(cfg)?;

        let endpoint_secs = cfg["endpointSeconds"]
            .as_f64()
            .unwrap_or(DEFAULT_ENDPOINT_SECS)
            .clamp(0.2, 10.0);
        let vad_threshold = cfg["vadThreshold"]
            .as_f64()
            .map(|v| v as f32)
            .unwrap_or(DEFAULT_VAD_THRESHOLD)
            .clamp(0.0005, 0.5);
        let max_utterance_secs = cfg["maxUtteranceSeconds"]
            .as_f64()
            .unwrap_or(DEFAULT_MAX_UTTERANCE_SECS)
            .clamp(2.0, 120.0);
        let timeout_secs = cfg["timeoutSeconds"]
            .as_f64()
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1.0, 120.0);

        Ok(OpenAiConfig {
            url,
            model,
            language,
            api_key,
            endpoint_samples: (endpoint_secs * RATE as f64) as u64,
            vad_threshold,
            max_utterance_samples: (max_utterance_secs * RATE as f64) as usize,
            timeout: Duration::from_secs_f64(timeout_secs),
        })
    }
}

fn load_api_key(cfg: &Value) -> Result<Option<String>, String> {
    if let Some(file) = cfg["apiKeyFile"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let path = expand_home(file);
        let contents = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read apiKeyFile {}: {e}", path.display()))?;
        let key = contents.trim();
        if key.is_empty() {
            return Err(format!("apiKeyFile {} is empty", path.display()));
        }
        return Ok(Some(key.to_string()));
    }
    if let Some(var) = cfg["apiKeyEnv"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let val = std::env::var(var)
            .map_err(|_| format!("apiKeyEnv environment variable {var:?} is not set"))?;
        let key = val.trim();
        if key.is_empty() {
            return Err(format!("apiKeyEnv environment variable {var:?} is empty"));
        }
        return Ok(Some(key.to_string()));
    }
    Ok(None)
}

fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

pub struct OpenAiRecognizer {
    cfg: OpenAiConfig,
    agent: ureq::Agent,
    total: u64,
    frame: Vec<f32>,
    pre_roll: VecDeque<f32>,
    /// Start sample index of the active utterance, if voice has been detected.
    start: Option<u64>,
    /// First and last sample index where RMS exceeded `vad_threshold` in the current utterance.
    first_voice: u64,
    last_voice: u64,
    /// Buffered 16 kHz mono samples for the active utterance.
    utterance: Vec<f32>,
}

impl OpenAiRecognizer {
    pub fn load(cfg: &Value) -> Result<Self, String> {
        let cfg = OpenAiConfig::from_value(cfg)?;
        let agent = ureq::AgentBuilder::new().timeout(cfg.timeout).build();
        eprintln!(
            "zora-listen: using OpenAI-compatible STT backend ({}, model={})",
            cfg.url, cfg.model
        );
        Ok(OpenAiRecognizer {
            cfg,
            agent,
            total: 0,
            frame: Vec::with_capacity(FRAME_SAMPLES),
            pre_roll: VecDeque::with_capacity(PRE_ROLL_SAMPLES + FRAME_SAMPLES),
            start: None,
            first_voice: 0,
            last_voice: 0,
            utterance: Vec::new(),
        })
    }

    fn flush(&mut self) -> Option<Utterance> {
        let start = self.start.take()?;
        let samples = std::mem::take(&mut self.utterance);
        let voice_span = self.last_voice.saturating_sub(self.first_voice);
        if voice_span < MIN_VOICE_SAMPLES {
            return None;
        }
        let end = self.last_voice.min(self.total);
        // Trim long trailing silence while keeping a small tail so final consonants aren't clipped.
        let keep_end = (self.last_voice + TRAIL_SAMPLES as u64).min(self.total);
        let keep_len = keep_end.saturating_sub(start) as usize;
        let trimmed = &samples[..keep_len.min(samples.len())];
        if trimmed.is_empty() {
            return None;
        }
        match self.transcribe_samples(trimmed) {
            Ok(Some(text)) => Some(Utterance { text, start, end }),
            Ok(None) => None,
            Err(e) => {
                eprintln!("zora-listen: openai transcribe error: {e}");
                None
            }
        }
    }

    fn transcribe_samples(&self, samples: &[f32]) -> Result<Option<String>, String> {
        let wav = encode_wav_pcm16(samples, RATE);
        let boundary = "----zora-stt-multipart-boundary-7f9a3e2c";
        let body = build_multipart(
            boundary,
            &wav,
            &self.cfg.model,
            self.cfg.language.as_deref(),
        );
        let mut req = self.agent.post(&self.cfg.url).set(
            "Content-Type",
            &format!("multipart/form-data; boundary={boundary}"),
        );
        if let Some(key) = &self.cfg.api_key {
            req = req.set("Authorization", &format!("Bearer {key}"));
        }
        let resp = req
            .send_bytes(&body)
            .map_err(|e| format!("HTTP request failed: {e}"))?;
        let text = resp
            .into_string()
            .map_err(|e| format!("failed to read response body: {e}"))?;
        let parsed = parse_transcription_response(&text);
        let clean = parsed.trim();
        if clean.is_empty() {
            Ok(None)
        } else {
            Ok(Some(clean.to_string()))
        }
    }
}

impl Recognizer for OpenAiRecognizer {
    fn accept(&mut self, samples: &[f32]) {
        for &s in samples {
            self.frame.push(s);
            self.total += 1;
            if self.frame.len() == FRAME_SAMPLES {
                let rms =
                    (self.frame.iter().map(|x| x * x).sum::<f32>() / FRAME_SAMPLES as f32).sqrt();
                let frame_start = self.total - FRAME_SAMPLES as u64;
                let threshold = if self.start.is_some() {
                    self.cfg.vad_threshold * VAD_SUSTAIN_RATIO
                } else {
                    self.cfg.vad_threshold
                };
                if rms >= threshold {
                    if self.start.is_none() {
                        let pre_len = self.pre_roll.len() as u64;
                        self.start = Some(frame_start.saturating_sub(pre_len));
                        self.first_voice = frame_start;
                        self.utterance.clear();
                        self.utterance.extend(self.pre_roll.drain(..));
                    }
                    self.last_voice = self.total;
                }
                if self.start.is_some() {
                    self.utterance.extend_from_slice(&self.frame);
                } else {
                    self.pre_roll.extend(self.frame.iter().copied());
                    while self.pre_roll.len() > PRE_ROLL_SAMPLES {
                        self.pre_roll.pop_front();
                    }
                }
                self.frame.clear();
            }
        }
    }

    fn partial(&mut self) -> String {
        String::new()
    }

    fn endpoint(&mut self) -> Option<Utterance> {
        self.start?;
        let silence = self.total.saturating_sub(self.last_voice);
        if silence >= self.cfg.endpoint_samples
            || self.utterance.len() >= self.cfg.max_utterance_samples
        {
            return self.flush();
        }
        None
    }

    fn finish(&mut self) -> Option<Utterance> {
        self.flush()
    }

    fn reset(&mut self) {
        self.total = 0;
        self.frame.clear();
        self.pre_roll.clear();
        self.start = None;
        self.first_voice = 0;
        self.last_voice = 0;
        self.utterance.clear();
    }
}

/// Encodes mono f32 samples in [-1.0, 1.0] as a 16-bit PCM WAV byte buffer.
fn encode_wav_pcm16(samples: &[f32], sample_rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for &s in samples {
        let clamped = s.clamp(-1.0, 1.0);
        let v = (clamped * i16::MAX as f32).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn build_multipart(boundary: &str, wav: &[u8], model: &str, language: Option<&str>) -> Vec<u8> {
    let mut body = Vec::with_capacity(wav.len() + 512);
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n",
    );
    body.extend_from_slice(b"Content-Type: audio/wav\r\n\r\n");
    body.extend_from_slice(wav);
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"model\"\r\n\r\n");
    body.extend_from_slice(model.as_bytes());
    body.extend_from_slice(b"\r\n");

    if let Some(lang) = language {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(b"Content-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(lang.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(b"Content-Disposition: form-data; name=\"response_format\"\r\n\r\n");
    body.extend_from_slice(b"json\r\n");

    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

fn parse_transcription_response(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body)
        && let Some(text) = v["text"].as_str()
    {
        return text.to_string();
    }
    body.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn tone(seconds: f64, amp: f32) -> Vec<f32> {
        let n = (seconds * RATE as f64) as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / RATE as f32).sin())
            .collect()
    }

    fn silence(seconds: f64) -> Vec<f32> {
        vec![0.0; (seconds * RATE as f64) as usize]
    }

    fn spawn_mock_server(
        response_body: &'static str,
    ) -> (String, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let mut content_length: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            loop {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&raw[..pos]);
                    for line in headers.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.eq_ignore_ascii_case("content-length")
                        {
                            content_length = v.trim().parse().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_length)
                    && raw.len() >= he + cl
                {
                    break;
                }
            }
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream.write_all(resp.as_bytes()).unwrap();
            raw
        });
        (format!("http://{addr}/v1/audio/transcriptions"), handle)
    }

    #[test]
    fn posts_wav_and_emits_utterance_on_endpoint() {
        let (url, server) = spawn_mock_server(r#"{"text": "hey zora run tests do it zora"}"#);
        let mut rec = OpenAiRecognizer::load(&json!({
            "url": url,
            "model": "parakeet",
            "language": "en",
            "endpointSeconds": 0.5,
        }))
        .unwrap();

        rec.accept(&silence(0.2));
        rec.accept(&tone(0.6, 0.2));
        assert!(rec.endpoint().is_none());
        rec.accept(&silence(0.6));
        let u = rec.endpoint().expect("expected utterance");
        assert_eq!(u.text, "hey zora run tests do it zora");
        assert!(u.end > u.start);

        let req_bytes = server.join().unwrap();
        let req_str = String::from_utf8_lossy(&req_bytes);
        assert!(req_str.contains("POST /v1/audio/transcriptions HTTP/1.1"));
        assert!(req_str.contains("name=\"model\"\r\n\r\nparakeet"));
        assert!(req_str.contains("name=\"language\"\r\n\r\nen"));
        assert!(req_bytes.windows(4).any(|w| w == b"RIFF"));
        assert!(req_bytes.windows(4).any(|w| w == b"WAVE"));
    }

    #[test]
    fn ignores_short_click_noise() {
        let mut rec = OpenAiRecognizer::load(&json!({
            "url": "http://127.0.0.1:1/v1/audio/transcriptions",
            "endpointSeconds": 0.3,
        }))
        .unwrap();

        rec.accept(&tone(0.05, 0.5));
        rec.accept(&silence(0.4));
        assert!(rec.endpoint().is_none());
    }

    #[test]
    fn reset_discards_buffered_utterance() {
        let mut rec = OpenAiRecognizer::load(&json!({
            "url": "http://127.0.0.1:1/v1/audio/transcriptions",
            "endpointSeconds": 0.3,
        }))
        .unwrap();

        rec.accept(&tone(0.5, 0.2));
        rec.reset();
        assert!(rec.finish().is_none());
    }

    #[test]
    fn normalizes_v1_base_url() {
        let cfg = OpenAiConfig::from_value(&json!({"url": "http://127.0.0.1:8573/v1"})).unwrap();
        assert_eq!(cfg.url, "http://127.0.0.1:8573/v1/audio/transcriptions");
    }

    #[test]
    fn loads_api_key_from_file() {
        let dir = std::env::temp_dir().join(format!("zora-openai-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let key_file = dir.join("key");
        std::fs::write(&key_file, "secret-token\n").unwrap();
        let cfg = OpenAiConfig::from_value(&json!({
            "url": "http://127.0.0.1:8573/v1/audio/transcriptions",
            "apiKeyFile": key_file.to_string_lossy(),
        }))
        .unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("secret-token"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_roll_and_sustain_hysteresis_preserve_soft_starts_and_endings() {
        let (url, server) = spawn_mock_server(r#"{"text": "hey zora do it zora"}"#);
        let mut rec = OpenAiRecognizer::load(&json!({
            "url": url,
            "endpointSeconds": 0.5,
            "vadThreshold": 0.01,
        }))
        .unwrap();

        // Quiet room floor (~0.0014) should not trigger speech.
        rec.accept(&tone(0.3, 0.002));
        assert!(rec.start.is_none());

        // Soft lead-in (~0.006 RMS) for 0.4s (< 600ms pre-roll), followed by louder speech,
        // then a softer ending (~0.006 RMS, >= sustain 0.005) for 0.8s that must NOT split early.
        rec.accept(&tone(0.4, 0.008)); // rms ~ 0.0057 (< 0.01)
        assert!(rec.start.is_none());
        rec.accept(&tone(0.4, 0.04)); // rms ~ 0.028 (>= 0.01) -> triggers with 600ms pre-roll
        assert!(rec.start.is_some());
        rec.accept(&tone(0.8, 0.009)); // rms ~ 0.0064 (>= sustain 0.005) -> keeps utterance open
        assert!(rec.endpoint().is_none(), "soft tail must not split early");

        // Now silence ends the utterance cleanly as one segment covering the soft start + soft tail.
        rec.accept(&silence(0.6));
        let u = rec.endpoint().expect("expected single combined utterance");
        assert_eq!(u.text, "hey zora do it zora");
        let dur_secs = (u.end - u.start) as f64 / RATE as f64;
        assert!(
            dur_secs >= 1.6,
            "expected pre-roll + loud + soft tail (>= 1.6s), got {dur_secs:.2}s"
        );
        let _ = server.join().unwrap();
    }
}
