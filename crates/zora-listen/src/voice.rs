//! Owner voice verification (me vs them) for Linux and Windows via sherpa-onnx WeSpeaker embeddings.
//!
//! Audio and voiceprints stay strictly local on this machine; `zorad` receives only `{min, max}` cosine
//! similarity scores per final transcript segment and labels segments `me`, `them`, or `mixed`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sherpa_onnx::{SpeakerEmbeddingExtractor, SpeakerEmbeddingExtractorConfig};
use std::io::{IsTerminal, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zora_plugin::listen::{FileInput, RATE, Recognizer, Resampler, VoiceScore, VoiceScorer};

pub const MODEL_NAME: &str = "wespeaker_en_voxceleb_resnet34_LM";
pub const MODEL_FILE: &str = "wespeaker_en_voxceleb_resnet34_LM.onnx";
const MODEL_URL: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/wespeaker_en_voxceleb_resnet34_LM.onnx";
const MODEL_SHA256: &str = "ce2c5db3fb2c438f1d58de35577c951bc27ea0d41ef74968de4a480a1a59e39b";

/// Less than this much voiced speech isn't scored.
pub const MIN_SCORE_SECONDS: f64 = 0.5;
/// Longer segments are split into windows of about this length, so one voice can't hide another.
pub const WINDOW_SECONDS: f64 = 3.0;
/// Minimum voiced speech needed to calibrate an owner voiceprint.
pub const MIN_ENROLL_SPEECH_SECONDS: f64 = 15.0;
/// Target voiced speech before auto-finishing calibration.
pub const DEFAULT_TARGET_SPEECH_SECONDS: f64 = 25.0;
/// Default wall-clock cap for calibration recording.
pub const DEFAULT_ENROLL_SECONDS: f64 = 45.0;

const USAGE: &str = "usage: zora-listen voice <command>

  setup [--force]     Download the local speaker verification model (~25 MB, once).
  enroll [--seconds 45] [--target-speech 25] [--file <wav>] [--owner-only] [--no-prompt] [--json]
                      Record your voice (or use a recording of only you), save your voiceprint,
                      and auto-calibrate the match threshold.
  status [--json]     Show model, voiceprint, and current voice settings.
  score <wav>         Transcribe a recording and show how much each line sounds like you.
  record <out.wav> [--seconds 60]
                      Record the microphone to a 16 kHz mono WAV file for testing; Enter stops early.
  forget [--reset-mode]
                      Delete the saved voiceprint (--reset-mode also sets voice.commands to anyone).";

const ENROLL_TEXT: &str = "Speak at your normal distance and volume. Zora is paused meanwhile.

  1. Read this:
     The quick brown fox jumps over the lazy dog, and then it naps in the sun.
     I'd like the parser to handle empty input, so please add a test for that case.
     Numbers help too: one, two, three, four, five, six, seven, eight, nine, ten.

  2. Say these the way you'd give a command, with a short pause between them:
     Hey Zora.  Run the tests.  Do it, Zora.  Stop.  Cancel that.  Yes.  No, not that one.

  3. Keep talking naturally until the progress bar fills (or press Enter after 15 s of speech).";

static CANCELLED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_cancel_signal(_: libc::c_int) {
    CANCELLED.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_cancel_handlers() {
    CANCELLED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_cancel_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGTERM,
            on_cancel_signal as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
fn install_cancel_handlers() {
    CANCELLED.store(false, Ordering::SeqCst);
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

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        home().join(rest)
    } else if p == "~" {
        home()
    } else {
        PathBuf::from(p)
    }
}

#[cfg(not(windows))]
fn models_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".local/share"))
        .join("zora/models")
}

#[cfg(windows)]
fn models_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join("AppData").join("Local"))
        .join("Zora")
        .join("models")
}

/// Directory holding `owner.json`. Matches `zora_core::config::voice_dir` and macOS `ZORA_VOICE_DIR`.
pub fn voice_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ZORA_VOICE_DIR")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join("AppData").join("Local"))
            .join("Zora")
            .join("voice")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(".local/share"))
            .join("zora/voice")
    }
}

pub fn profile_path() -> PathBuf {
    voice_dir().join("owner.json")
}

pub fn model_path(config: &Value) -> PathBuf {
    if let Some(p) = config["voiceModel"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return expand_tilde(p);
    }
    if let Some(p) = std::env::var_os("ZORA_VOICE_MODEL")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    models_dir().join(MODEL_FILE)
}

pub fn model_installed(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    std::fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok().map(|t| (t, m.len())))
}

/// Enrolled owner voiceprint: one L2-normalized embedding vector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VoiceProfile {
    pub model: String,
    pub embedding: Vec<f32>,
    pub seconds: f64,
    pub created: String,
}

impl VoiceProfile {
    pub fn load_from(path: &Path) -> Option<Self> {
        let data = std::fs::read(path).ok()?;
        let p: VoiceProfile = serde_json::from_slice(&data).ok()?;
        if p.embedding.is_empty() || !p.embedding.iter().all(|x| x.is_finite()) {
            return None;
        }
        Some(p)
    }

    pub fn load() -> Option<Self> {
        Self::load_from(&profile_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            create_private_dir(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let tmp = path.with_file_name(format!(
            ".owner.{}.{}.tmp",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let write_res = (|| -> std::io::Result<()> {
            let mut f = create_private_file(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()
        })();
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("{}: {e}", tmp.display()));
        }
        std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Civil date conversion (Howard Hinnant's algorithm) so we need no extra chrono crate.
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let h = rem / 3600;
    let m = (rem % 3600) / 60;
    let s = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

// MARK: Model setup

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn setup_model(config: &Value, force: bool) -> Result<PathBuf, String> {
    let dest = model_path(config);
    if !force && model_installed(&dest) {
        return Ok(dest);
    }
    let parent = dest
        .parent()
        .ok_or_else(|| format!("invalid speaker model path: {}", dest.display()))?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;

    let lock_path = parent.join(".voice-setup.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    lock.lock()
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;

    // Another setup may have finished while we waited for the lock.
    if !force && model_installed(&dest) {
        return Ok(dest);
    }

    let tmp = parent.join(format!(
        ".{MODEL_FILE}.{}.{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    eprintln!("zora-listen: downloading {MODEL_FILE} (~25 MB)...");
    let mut child = Command::new(curl)
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--retry",
            "3",
            "--output",
        ])
        .arg(&tmp)
        .arg(MODEL_URL)
        .spawn()
        .map_err(|e| format!("cannot run {curl}: {e}"))?;
    let status = loop {
        if CANCELLED.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_file(&tmp);
            return Err("calibration cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("cannot wait for {curl}: {e}"));
            }
        }
    };
    if !status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("download failed for {MODEL_URL} ({status})"));
    }
    if CANCELLED.load(Ordering::SeqCst) {
        let _ = std::fs::remove_file(&tmp);
        return Err("calibration cancelled".into());
    }
    let digest = match sha256_file(&tmp) {
        Ok(d) => d,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if digest != MODEL_SHA256 {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "checksum mismatch for {MODEL_FILE}: expected {MODEL_SHA256}, got {digest}"
        ));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", dest.display())
    })?;
    Ok(dest)
}

// MARK: Signal processing and calibration math

pub fn normalize(v: &[f32]) -> Result<Vec<f32>, String> {
    let norm = v
        .iter()
        .map(|x| (*x as f64) * (*x as f64))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm <= 1e-6 {
        return Err("empty speaker embedding".into());
    }
    let inv = (1.0 / norm) as f32;
    Ok(v.iter().map(|x| x * inv).collect())
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Keeps voiced 100 ms frames above both the dynamic speech gate (-20 dB below peak) and any elevated
/// ambient room noise floor, so quiet pauses and mic hum don't pollute 3 s speaker-verification windows.
pub fn voiced(audio: &[f32]) -> Vec<f32> {
    let frame = (RATE as usize) / 10;
    if audio.len() < frame {
        return Vec::new();
    }
    let frames: Vec<&[f32]> = audio.chunks_exact(frame).collect();
    let rms: Vec<f32> = frames.iter().map(|f| frame_rms(f)).collect();
    let (_, gate) = voiced_loud_and_gate(&rms);
    let mut out = Vec::new();
    for (f, r) in frames.into_iter().zip(rms) {
        if r > gate {
            out.extend_from_slice(f);
        }
    }
    out
}

pub fn frame_rms(frame: &[f32]) -> f32 {
    if frame.is_empty() {
        return 0.0;
    }
    let mean_sq = frame.iter().map(|x| x * x).sum::<f32>() / frame.len() as f32;
    mean_sq.sqrt()
}

fn voiced_loud_and_gate(rms: &[f32]) -> (f32, f32) {
    if rms.is_empty() {
        return (0.0, 0.002);
    }
    let mut sorted = rms.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    // Skip up to 3 loudest frames (300 ms) so isolated clicks don't dominate, while still finding short
    // speech inside long segments (where raw p95 would land in room noise when speech is < 5% of audio).
    let loud_idx = n - 1 - (n / 20).min(3);
    let loud = sorted[loud_idx];
    // When at least ~10% of frames represent an ambient floor well below speech peak, set the gate safely
    // above that ambient hum so room noise doesn't leak into 3 s verification windows.
    let floor = sorted[n / 10];
    let noise_gate = if floor < loud * 0.30 {
        (floor * 2.0).min(loud * 0.35)
    } else {
        0.0
    };
    let gate = (loud * 0.1).max(noise_gate).max(0.002);
    (loud, gate)
}

/// Exact voiced speech duration (in seconds) computed from collected 100 ms frame RMS values.
/// Ignores steady low-level room/fan noise before real speech has been detected.
pub fn voiced_seconds_from_rms(rms: &[f32]) -> f64 {
    if rms.is_empty() {
        return 0.0;
    }
    let (loud, gate) = voiced_loud_and_gate(rms);
    if loud < 0.008 {
        return 0.0;
    }
    let kept = rms.iter().filter(|&&r| r > gate).count();
    kept as f64 * 0.1
}

/// Splits `count` samples into ~3 s windows; a short remainder (<= 1.5 s) joins the last window.
#[allow(clippy::single_range_in_vec_init)]
pub fn windows(count: usize, rate: usize) -> Vec<Range<usize>> {
    let size = (WINDOW_SECONDS as usize) * rate;
    if count <= size + size / 2 {
        return vec![0..count];
    }
    let mut out = Vec::new();
    let mut a = 0;
    while count - a > size + size / 2 {
        out.push(a..(a + size));
        a += size;
    }
    out.push(a..count);
    out
}

#[derive(Debug, Clone)]
pub struct CalibrationResult {
    pub embedding: Vec<f32>,
    pub seconds: f64,
    pub threshold: f32,
    pub score_min: f32,
    pub score_median: f32,
    pub score_max: f32,
}

type EmbedFn<'a> = &'a mut dyn FnMut(&[f32]) -> Result<Vec<f32>, String>;

/// Builds the owner voiceprint and auto-calibrates `voice.threshold` using leave-one-window-out scoring
/// of 0.75 s short phrases (matching the voiced portion of a quick command like "Do it, Zora").
pub fn calibrate_with_embedder(
    speech: &[f32],
    embed: EmbedFn<'_>,
) -> Result<CalibrationResult, String> {
    let rate = RATE as usize;
    let secs = speech.len() as f64 / rate as f64;
    if secs < MIN_ENROLL_SPEECH_SECONDS {
        return Err(format!(
            "only {:.0} s of clear speech detected (need at least {:.0} s); try speaking closer or louder",
            secs, MIN_ENROLL_SPEECH_SECONDS
        ));
    }
    let size = (WINDOW_SECONDS as usize) * rate;
    let mut starts = Vec::new();
    let mut a = 0usize;
    while a + rate <= speech.len() {
        starts.push(a);
        a += size;
    }
    if starts.len() < 2 {
        return Err("need more speech for calibration".into());
    }
    let mut embeddings: Vec<Vec<f32>> = Vec::with_capacity(starts.len());
    for &s in &starts {
        let end = (s + size).min(speech.len());
        embeddings.push(embed(&speech[s..end])?);
    }
    let dim = embeddings[0].len();
    let mut sum = vec![0.0f32; dim];
    for e in &embeddings {
        if e.len() != dim {
            return Err("inconsistent embedding dimension".into());
        }
        for (acc, &x) in sum.iter_mut().zip(e.iter()) {
            *acc += x;
        }
    }
    let owner_embedding = normalize(&sum)?;

    let piece = (rate * 3) / 4; // 0.75 s
    let mut short_scores: Vec<f32> = Vec::new();
    for (k, &win_start) in starts.iter().enumerate() {
        let mut diff = sum.clone();
        for (acc, &x) in diff.iter_mut().zip(embeddings[k].iter()) {
            *acc -= x;
        }
        let others = normalize(&diff)?;
        let win_end = (win_start + size).min(speech.len());
        let mut b = win_start;
        while b + piece <= win_end {
            if let Ok(e) = embed(&speech[b..(b + piece)]) {
                short_scores.push(dot(&e, &others));
            }
            b += piece;
        }
    }
    if short_scores.is_empty() {
        return Err("could not compute calibration scores from the recording".into());
    }
    short_scores.sort_by(|a, b| a.total_cmp(b));
    let score_min = short_scores[0];
    let score_max = *short_scores.last().unwrap();
    let score_median = short_scores[short_scores.len() / 2];
    let p10 = short_scores[short_scores.len() / 10];
    let threshold = ((p10 - 0.05).clamp(0.20, 0.65) * 100.0).round() / 100.0;

    Ok(CalibrationResult {
        embedding: owner_embedding,
        seconds: secs,
        threshold,
        score_min,
        score_median,
        score_max,
    })
}

// MARK: Sherpa ONNX speaker embedder + live hot-reloading scorer

pub struct Embedder {
    extractor: SpeakerEmbeddingExtractor,
}

impl Embedder {
    pub fn load(model: &Path) -> Result<Self, String> {
        if !model_installed(model) {
            return Err(format!(
                "speaker model not installed at {}; run `zorad voice setup`",
                model.display()
            ));
        }
        let cfg = SpeakerEmbeddingExtractorConfig {
            model: Some(model.to_string_lossy().into_owned()),
            num_threads: 1,
            debug: false,
            provider: Some("cpu".into()),
        };
        let extractor = SpeakerEmbeddingExtractor::create(&cfg).ok_or_else(|| {
            format!(
                "cannot load speaker verification model from {}",
                model.display()
            )
        })?;
        Ok(Embedder { extractor })
    }

    pub fn dim(&self) -> usize {
        self.extractor.dim().max(0) as usize
    }

    pub fn embed(&self, audio: &[f32]) -> Result<Vec<f32>, String> {
        if audio.is_empty() {
            return Err("no audio".into());
        }
        let stream = self
            .extractor
            .create_stream()
            .ok_or("cannot create speaker embedding stream")?;
        stream.accept_waveform(RATE as i32, audio);
        stream.input_finished();
        if !self.extractor.is_ready(&stream) {
            return Err("not enough audio for speaker embedding".into());
        }
        let raw = self
            .extractor
            .compute(&stream)
            .ok_or("speaker model produced no embedding")?;
        normalize(&raw)
    }

    pub fn score_against(&self, audio: &[f32], profile: &VoiceProfile) -> Option<VoiceScore> {
        if profile.embedding.len() != self.dim() {
            return None;
        }
        let speech = voiced(audio);
        let rate = RATE as usize;
        if (speech.len() as f64) < MIN_SCORE_SECONDS * (rate as f64) {
            return None;
        }
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        let mut count = 0usize;
        for w in windows(speech.len(), rate) {
            if let Ok(emb) = self.embed(&speech[w]) {
                let s = dot(&emb, &profile.embedding);
                if s.is_finite() {
                    lo = lo.min(s);
                    hi = hi.max(s);
                    count += 1;
                }
            }
        }
        (count > 0).then_some(VoiceScore { min: lo, max: hi })
    }
}

/// Hot-reloading `VoiceScorer` used by `zora-listen`.
/// Lazily loads the ONNX speaker model only once an owner voiceprint exists, so users who don't enroll
/// pay zero extra CPU or RAM overhead. Picks up new or removed voiceprints within ~2 s without restart.
pub struct LiveVoiceScorer {
    model_path: PathBuf,
    profile_path: PathBuf,
    last_profile_stamp: Option<(SystemTime, u64)>,
    last_model_stamp: Option<(SystemTime, u64)>,
    profile: Option<VoiceProfile>,
    embedder: Option<Embedder>,
    warned_missing_model: bool,
}

impl LiveVoiceScorer {
    pub fn new(config: &Value) -> Self {
        Self::with_paths(model_path(config), profile_path())
    }

    fn with_paths(model_path: PathBuf, profile_path: PathBuf) -> Self {
        let mut s = LiveVoiceScorer {
            model_path,
            profile_path,
            last_profile_stamp: None,
            last_model_stamp: None,
            profile: None,
            embedder: None,
            warned_missing_model: false,
        };
        s.refresh();
        s
    }
}

impl VoiceScorer for LiveVoiceScorer {
    fn refresh(&mut self) {
        let profile_stamp = file_stamp(&self.profile_path);
        let model_stamp = file_stamp(&self.model_path);
        // Fast path: neither owner.json nor the speaker model file changed on disk.
        if profile_stamp == self.last_profile_stamp && model_stamp == self.last_model_stamp {
            return;
        }
        let model_changed = model_stamp != self.last_model_stamp;
        self.last_profile_stamp = profile_stamp;
        self.last_model_stamp = model_stamp;
        if model_changed {
            // Drop any stale embedder so a newly installed or repaired model is loaded fresh.
            self.embedder = None;
            self.warned_missing_model = false;
        }
        let Some(_) = profile_stamp else {
            if self.profile.take().is_some() {
                eprintln!("zora-listen: owner voiceprint removed; voice scoring disabled");
            }
            return;
        };
        let Some(profile) = VoiceProfile::load_from(&self.profile_path) else {
            eprintln!(
                "zora-listen: could not parse voiceprint at {}",
                self.profile_path.display()
            );
            self.profile = None;
            return;
        };
        if self.embedder.is_none() {
            if !model_installed(&self.model_path) {
                if !self.warned_missing_model {
                    self.warned_missing_model = true;
                    eprintln!(
                        "zora-listen: voiceprint found but speaker model missing at {}; run `zorad voice setup`",
                        self.model_path.display()
                    );
                }
                self.profile = None;
                return;
            }
            match Embedder::load(&self.model_path) {
                Ok(e) => {
                    self.warned_missing_model = false;
                    self.embedder = Some(e);
                }
                Err(e) => {
                    eprintln!("zora-listen: {e}");
                    self.profile = None;
                    return;
                }
            }
        }
        if let Some(emb) = &self.embedder {
            if profile.embedding.len() != emb.dim() {
                eprintln!(
                    "zora-listen: voiceprint dimension ({}) does not match model ({}); please recalibrate",
                    profile.embedding.len(),
                    emb.dim()
                );
                self.profile = None;
                return;
            }
            eprintln!(
                "zora-listen: loaded owner voiceprint ({:.0} s speech, model={})",
                profile.seconds, profile.model
            );
            self.profile = Some(profile);
        }
    }

    fn active(&self) -> bool {
        self.profile.is_some() && self.embedder.is_some()
    }

    fn score(&mut self, samples: &[f32]) -> Option<VoiceScore> {
        let (emb, profile) = (self.embedder.as_ref()?, self.profile.as_ref()?);
        emb.score_against(samples, profile)
    }
}

// MARK: CLI subcommands (`zora-listen voice ...` / `zorad voice ...`)

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn zorad_bin() -> PathBuf {
    if let Some(p) = std::env::var_os("ZORA_BIN")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let name = format!("zorad{}", std::env::consts::EXE_SUFFIX);
    if let Ok(exe) = std::env::current_exe()
        && let Some(sib) = exe.parent().map(|d| d.join(&name))
        && sib.is_file()
    {
        return sib;
    }
    PathBuf::from(name)
}

fn run_zorad(args: &[&str]) -> Result<String, String> {
    let bin = zorad_bin();
    let mut cmd = Command::new(&bin);
    if let Some(cfg) = std::env::var_os("ZORA_CONFIG")
        && !cfg.is_empty()
    {
        cmd.arg("--config").arg(cfg);
    }
    cmd.args(args);
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {}: {e}", bin.display()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("zorad exited with {}", out.status)
        } else {
            err
        })
    }
}

/// Pauses Zora while calibrating (if it was listening) and resumes it automatically on Drop,
/// even if calibration fails or receives SIGINT/SIGTERM.
struct ResumeGuard {
    should_resume: bool,
}

impl ResumeGuard {
    fn pause_if_listening() -> Self {
        let listening = run_zorad(&["status"])
            .map(|out| out.contains("listening: on"))
            .unwrap_or(false);
        if listening && run_zorad(&["pause", "5m"]).is_ok() {
            ResumeGuard {
                should_resume: true,
            }
        } else {
            ResumeGuard {
                should_resume: false,
            }
        }
    }

    fn resume_now(&mut self) {
        if self.should_resume {
            self.should_resume = false;
            let _ = run_zorad(&["resume"]);
        }
    }
}

impl Drop for ResumeGuard {
    fn drop(&mut self) {
        self.resume_now();
    }
}

fn emit_json(v: Value) {
    println!("{v}");
    let _ = std::io::stdout().flush();
}

/// Audio level in 0.0..=1.0 mapped logarithmically (-55 dBFS to -10 dBFS) for responsive metering.
fn level_from_rms(rms: f32) -> f32 {
    if rms <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 55.0) / 45.0).clamp(0.0, 1.0)
}

/// Records the default microphone to 16 kHz mono f32 samples via cpal.
/// Supports early finish (newline / `"finish"` on stdin) and clean cancellation (SIGTERM/SIGINT or `"cancel"`).
fn record_mic(
    max_seconds: f64,
    target_speech_seconds: Option<f64>,
    json_mode: bool,
    show_progress: bool,
) -> Result<Vec<f32>, String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, SizedSample};

    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or("no default microphone device found")?;
    let supported = device
        .default_input_config()
        .map_err(|e| format!("cannot inspect microphone: {e}"))?;
    let config: cpal::StreamConfig = supported.config();
    let channels = config.channels;
    let rate = config.sample_rate;

    let samples_buf: Arc<Mutex<Vec<f32>>> = Arc::new(Mutex::new(Vec::new()));
    let resampler = Arc::new(Mutex::new(Resampler::new(rate)));
    let err_msg: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    fn build_rec<T>(
        device: &cpal::Device,
        config: cpal::StreamConfig,
        channels: u16,
        buf: Arc<Mutex<Vec<f32>>>,
        resampler: Arc<Mutex<Resampler>>,
        err_slot: Arc<Mutex<Option<String>>>,
    ) -> Result<cpal::Stream, cpal::Error>
    where
        T: SizedSample + Send + 'static,
        f32: cpal::FromSample<T>,
    {
        let mut raw = Vec::new();
        let mut mono = Vec::new();
        device.build_input_stream::<T, _, _>(
            config,
            move |data: &[T], _| {
                raw.clear();
                raw.extend(
                    data.iter()
                        .map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s)),
                );
                mono.clear();
                if let Ok(mut r) = resampler.lock() {
                    r.process(&raw, channels, &mut mono);
                }
                if let Ok(mut b) = buf.lock() {
                    b.extend_from_slice(&mono);
                }
            },
            move |err| {
                if let Ok(mut slot) = err_slot.lock()
                    && slot.is_none()
                {
                    *slot = Some(format!("microphone error: {err}"));
                }
            },
            None,
        )
    }

    let stream = match supported.sample_format() {
        SampleFormat::F32 => build_rec::<f32>(
            &device,
            config,
            channels,
            samples_buf.clone(),
            resampler.clone(),
            err_msg.clone(),
        ),
        SampleFormat::I16 => build_rec::<i16>(
            &device,
            config,
            channels,
            samples_buf.clone(),
            resampler.clone(),
            err_msg.clone(),
        ),
        SampleFormat::I32 => build_rec::<i32>(
            &device,
            config,
            channels,
            samples_buf.clone(),
            resampler.clone(),
            err_msg.clone(),
        ),
        SampleFormat::U16 => build_rec::<u16>(
            &device,
            config,
            channels,
            samples_buf.clone(),
            resampler.clone(),
            err_msg.clone(),
        ),
        SampleFormat::I8 => build_rec::<i8>(
            &device,
            config,
            channels,
            samples_buf.clone(),
            resampler.clone(),
            err_msg.clone(),
        ),
        f => return Err(format!("unsupported microphone sample format {f}")),
    }
    .map_err(|e| format!("cannot open microphone: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("cannot start microphone capture: {e}"))?;

    let mut finish_requested = false;
    let mut stdin_poller = (json_mode || is_stdin_tty()).then(|| StdinPoller::new(json_mode));

    let start = Instant::now();
    let frame_len = (RATE as usize) / 10; // 100 ms
    let mut rms_frames: Vec<f32> = Vec::new();
    let mut analyzed_samples = 0usize;

    let result = loop {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(poller) = stdin_poller.as_mut() {
            match poller.poll() {
                StdinEvent::None => {}
                StdinEvent::Finish => finish_requested = true,
                StdinEvent::Cancel => break Err("calibration cancelled".into()),
            }
        }
        if CANCELLED.load(Ordering::SeqCst) {
            break Err("calibration cancelled".into());
        }
        if let Some(e) = err_msg.lock().ok().and_then(|mut g| g.take()) {
            break Err(e);
        }
        let elapsed = start.elapsed().as_secs_f64();
        let mut latest_rms = 0.0f32;
        if let Ok(buf) = samples_buf.lock() {
            while analyzed_samples + frame_len <= buf.len() {
                let r = frame_rms(&buf[analyzed_samples..analyzed_samples + frame_len]);
                rms_frames.push(r);
                latest_rms = r;
                analyzed_samples += frame_len;
            }
        }
        let speech_secs = voiced_seconds_from_rms(&rms_frames);
        let level = level_from_rms(latest_rms);
        let can_finish = speech_secs >= MIN_ENROLL_SPEECH_SECONDS;

        if json_mode {
            emit_json(json!({
                "phase": "recording",
                "elapsed": (elapsed * 10.0).round() / 10.0,
                "maxSeconds": max_seconds,
                "speechSeconds": (speech_secs * 10.0).round() / 10.0,
                "minSpeechSeconds": MIN_ENROLL_SPEECH_SECONDS,
                "targetSpeechSeconds": target_speech_seconds.unwrap_or(max_seconds),
                "level": (level * 100.0).round() / 100.0,
                "canFinish": can_finish,
            }));
        } else if show_progress {
            let target = target_speech_seconds.unwrap_or(max_seconds);
            let frac = (speech_secs / target).clamp(0.0, 1.0);
            let filled = (frac * 18.0).round() as usize;
            let bar: String = "█".repeat(filled) + &"░".repeat(18usize.saturating_sub(filled));
            let meter_n = (level * 8.0).round() as usize;
            let meter: String = "▮".repeat(meter_n) + &"·".repeat(8usize.saturating_sub(meter_n));
            let left = (max_seconds - elapsed).max(0.0).ceil() as u64;
            let hint = if can_finish {
                "  [Enter to finish]"
            } else {
                ""
            };
            eprint!(
                "\r  [{bar}] {:4.1}s / {:.0}s speech  ({:2}s left)  mic {meter}{hint}   ",
                speech_secs, target, left
            );
            let _ = std::io::stderr().flush();
        }

        if let Some(target) = target_speech_seconds {
            if speech_secs >= target {
                break Ok(());
            }
            if finish_requested && can_finish {
                break Ok(());
            }
        } else if finish_requested {
            break Ok(());
        }

        if elapsed >= max_seconds {
            break Ok(());
        }
    };

    let _ = stream.pause();
    drop(stream);
    if !json_mode && show_progress {
        eprintln!();
    }
    result?;
    let out = samples_buf
        .lock()
        .map(|b| b.clone())
        .map_err(|_| "microphone buffer poisoned".to_string())?;
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinEvent {
    None,
    Finish,
    Cancel,
}

/// Non-blocking stdin reader used during microphone recording so we never leave a detached thread
/// blocked on `read_line()` that would steal input from the post-enrollment confirmation prompt.
struct StdinPoller {
    json_mode: bool,
    buf: Vec<u8>,
}

impl StdinPoller {
    fn new(json_mode: bool) -> Self {
        StdinPoller {
            json_mode,
            buf: Vec::new(),
        }
    }

    fn consume_bytes(&mut self, bytes: &[u8]) -> StdinEvent {
        let mut ev = StdinEvent::None;
        for &b in bytes {
            if b == b'\n' || b == b'\r' {
                let line = String::from_utf8_lossy(&self.buf)
                    .trim()
                    .to_ascii_lowercase();
                self.buf.clear();
                if line == "cancel" || line == "abort" {
                    return StdinEvent::Cancel;
                }
                ev = StdinEvent::Finish;
            } else if self.buf.len() < 256 {
                self.buf.push(b);
            }
        }
        ev
    }

    #[cfg(unix)]
    fn poll(&mut self) -> StdinEvent {
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 0) };
        if ready <= 0 {
            return StdinEvent::None;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            let mut tmp = [0u8; 256];
            let n = unsafe { libc::read(libc::STDIN_FILENO, tmp.as_mut_ptr().cast(), tmp.len()) };
            if n == 0 {
                return if self.json_mode {
                    StdinEvent::Cancel
                } else {
                    StdinEvent::None
                };
            }
            if n > 0 {
                return self.consume_bytes(&tmp[..n as usize]);
            }
        } else if (pfd.revents & (libc::POLLHUP | libc::POLLERR)) != 0 && self.json_mode {
            return StdinEvent::Cancel;
        }
        StdinEvent::None
    }

    #[cfg(windows)]
    fn poll(&mut self) -> StdinEvent {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            GetNumberOfConsoleInputEvents, GetStdHandle, INPUT_RECORD, KEY_EVENT,
            ReadConsoleInputW, STD_INPUT_HANDLE,
        };
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        const VK_RETURN: u16 = 0x0D;
        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return StdinEvent::None;
        }
        if is_stdin_tty() {
            let mut count = 0u32;
            if unsafe { GetNumberOfConsoleInputEvents(handle, &mut count) } == 0 || count == 0 {
                return StdinEvent::None;
            }
            let mut recs = [unsafe { std::mem::zeroed::<INPUT_RECORD>() }; 16];
            let mut read = 0u32;
            if unsafe { ReadConsoleInputW(handle, recs.as_mut_ptr(), recs.len() as u32, &mut read) }
                == 0
            {
                return StdinEvent::None;
            }
            for rec in &recs[..read as usize] {
                if rec.EventType as u32 == KEY_EVENT {
                    let key = unsafe { rec.Event.KeyEvent };
                    if key.bKeyDown != 0 && key.wVirtualKeyCode == VK_RETURN {
                        return StdinEvent::Finish;
                    }
                }
            }
            return StdinEvent::None;
        }
        let mut avail = 0u32;
        if unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &mut avail,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return if self.json_mode {
                StdinEvent::Cancel
            } else {
                StdinEvent::None
            };
        }
        if avail == 0 {
            return StdinEvent::None;
        }
        let mut tmp = vec![0u8; (avail as usize).min(256)];
        match std::io::stdin().lock().read(&mut tmp) {
            Ok(0) if self.json_mode => StdinEvent::Cancel,
            Ok(n) if n > 0 => self.consume_bytes(&tmp[..n]),
            _ => StdinEvent::None,
        }
    }
}

fn is_stdin_tty() -> bool {
    std::io::stdin().is_terminal()
}

fn write_wav_mono16k(audio: &[f32], path: &Path) -> Result<(), String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w =
        hound::WavWriter::create(path, spec).map_err(|e| format!("{}: {e}", path.display()))?;
    for &s in audio {
        let clamped = s.clamp(-1.0, 1.0);
        let sample = (clamped * i16::MAX as f32).round() as i16;
        w.write_sample(sample)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    w.finalize().map_err(|e| format!("{}: {e}", path.display()))
}

pub fn run_cli(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("help" | "-h" | "--help") => {
            println!("{USAGE}");
            0
        }
        Some("setup") => {
            let force = has_flag(&args[1..], "--force");
            match setup_model(&json!({}), force) {
                Ok(path) => {
                    println!("speaker model ready at {}", path.display());
                    0
                }
                Err(e) => {
                    eprintln!("zora voice setup: {e}");
                    1
                }
            }
        }
        Some("enroll") => cli_enroll(&args[1..]),
        Some("status") => cli_status(&args[1..]),
        Some("score") => cli_score(&args[1..]),
        Some("record") => cli_record(&args[1..]),
        Some("forget") => cli_forget(&args[1..]),
        Some(other) => {
            eprintln!("zora voice: unknown subcommand '{other}'\n{USAGE}");
            2
        }
    }
}

fn cli_enroll(args: &[String]) -> i32 {
    let json_mode = has_flag(args, "--json");
    let owner_only = has_flag(args, "--owner-only");
    let no_prompt = has_flag(args, "--no-prompt");
    let file = flag(args, "--file");
    let max_seconds = flag(args, "--seconds")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(DEFAULT_ENROLL_SECONDS)
        .clamp(15.0, 180.0);
    let target_speech = flag(args, "--target-speech")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(DEFAULT_TARGET_SPEECH_SECONDS)
        .clamp(MIN_ENROLL_SPEECH_SECONDS, max_seconds);

    let fail = |msg: String| -> i32 {
        if json_mode {
            emit_json(json!({"phase": "error", "error": msg}));
        } else {
            eprintln!("zora voice enroll: {msg}");
        }
        1
    };

    install_cancel_handlers();

    let mpath = model_path(&json!({}));
    if !model_installed(&mpath) {
        if json_mode {
            emit_json(json!({
                "phase": "downloading",
                "message": "Downloading speaker model (~25 MB)…"
            }));
        }
        if let Err(e) = setup_model(&json!({}), false) {
            return fail(e);
        }
    }
    if CANCELLED.load(Ordering::SeqCst) {
        return fail("calibration cancelled".into());
    }

    let audio = if let Some(path_str) = file {
        let p = expand_tilde(&path_str);
        match FileInput::open_wav(&p) {
            Ok(fi) => fi.mono16k(),
            Err(e) => return fail(e),
        }
    } else {
        let mut guard = ResumeGuard::pause_if_listening();
        if !json_mode {
            if guard.should_resume {
                println!(
                    "Zora is paused while you calibrate (it resumes afterwards, or in 5 min).\n"
                );
            }
            println!("{ENROLL_TEXT}\n");
        }
        let rec = record_mic(max_seconds, Some(target_speech), json_mode, !json_mode);
        guard.resume_now();
        match rec {
            Ok(a) => a,
            Err(e) => return fail(e),
        }
    };

    let speech = voiced(&audio);
    let speech_secs = speech.len() as f64 / RATE as f64;
    if json_mode {
        emit_json(json!({
            "phase": "calibrating",
            "speechSeconds": (speech_secs * 10.0).round() / 10.0
        }));
    } else {
        println!(
            "speech: {:.1} s of {:.1} s — computing voiceprint…",
            speech_secs,
            audio.len() as f64 / RATE as f64
        );
    }

    let embedder = match Embedder::load(&mpath) {
        Ok(e) => e,
        Err(e) => return fail(e),
    };
    let cal = match calibrate_with_embedder(&speech, &mut |slice| {
        if CANCELLED.load(Ordering::SeqCst) {
            return Err("calibration cancelled".into());
        }
        embedder.embed(slice)
    }) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    if CANCELLED.load(Ordering::SeqCst) {
        return fail("calibration cancelled".into());
    }

    let profile = VoiceProfile {
        model: MODEL_NAME.into(),
        embedding: cal.embedding,
        seconds: (cal.seconds * 10.0).round() / 10.0,
        created: utc_now_rfc3339(),
    };
    let ppath = profile_path();
    if let Err(e) = profile.save_to(&ppath) {
        return fail(e);
    }

    let current_settings: Option<Value> = run_zorad(&["settings"])
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let current_commands = current_settings
        .as_ref()
        .and_then(|v| v["voice"]["commands"].as_str())
        .unwrap_or("anyone")
        .to_string();

    let round2 = |x: f32| ((x as f64) * 100.0).round() / 100.0;
    let threshold_json = round2(cal.threshold);
    let mut voice_patch = serde_json::Map::new();
    voice_patch.insert("threshold".into(), json!(threshold_json));
    let mut final_commands = current_commands.clone();
    if owner_only {
        voice_patch.insert("commands".into(), json!("owner"));
        final_commands = "owner".into();
    } else if !json_mode && !no_prompt && current_commands != "owner" && is_stdin_tty() {
        print!("\nOnly run commands spoken in your voice? [Y/n] ");
        let _ = std::io::stdout().flush();
        let mut ans = String::new();
        let _ = std::io::stdin().read_line(&mut ans);
        if CANCELLED.load(Ordering::SeqCst) {
            return fail("calibration cancelled".into());
        }
        if !ans.trim().to_ascii_lowercase().starts_with('n') {
            voice_patch.insert("commands".into(), json!("owner"));
            final_commands = "owner".into();
        }
    }

    if CANCELLED.load(Ordering::SeqCst) {
        return fail("calibration cancelled".into());
    }
    let patch = json!({ "voice": voice_patch }).to_string();
    if let Err(e) = run_zorad(&["settings", "set", &patch]) {
        return fail(format!(
            "voiceprint saved, but settings weren't updated: {e}"
        ));
    }

    if json_mode {
        emit_json(json!({
            "phase": "done",
            "seconds": profile.seconds,
            "threshold": threshold_json,
            "scoreMin": round2(cal.score_min),
            "scoreMedian": round2(cal.score_median),
            "scoreMax": round2(cal.score_max),
            "commands": final_commands,
        }));
    } else {
        println!(
            "your short phrases scored {:.2}–{:.2} (median {:.2}); threshold set to {:.2}",
            cal.score_min, cal.score_max, cal.score_median, cal.threshold
        );
        println!("saved: {}", ppath.display());
        if final_commands == "owner" {
            println!(
                "Only your voice runs commands now. Zora picks up the voiceprint within ~2 s."
            );
        } else {
            println!(
                "Voiceprint active for Me/Them labels; anyone can still run commands (toggle Only My Voice in tray settings)."
            );
        }
    }
    0
}

fn cli_status(args: &[String]) -> i32 {
    let json_mode = has_flag(args, "--json");
    let mpath = model_path(&json!({}));
    let installed = model_installed(&mpath);
    let profile = VoiceProfile::load();
    let settings: Option<Value> = run_zorad(&["settings"])
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let voice_cfg = settings.as_ref().and_then(|s| s.get("voice"));

    if json_mode {
        emit_json(json!({
            "modelInstalled": installed,
            "modelPath": mpath,
            "enrolled": profile.is_some(),
            "profile": profile.as_ref().map(|p| json!({
                "model": p.model,
                "seconds": p.seconds,
                "created": p.created,
                "dim": p.embedding.len(),
            })),
            "voice": voice_cfg,
        }));
        return 0;
    }

    println!(
        "model: {} ({})",
        if installed {
            "installed"
        } else {
            "not installed"
        },
        mpath.display()
    );
    match profile {
        Some(p) => println!(
            "voiceprint: enrolled {} from {:.0} s of speech ({}, dim={})",
            p.created,
            p.seconds,
            p.model,
            p.embedding.len()
        ),
        None => println!("voiceprint: none (run `zorad voice enroll`)"),
    }
    if let Some(v) = voice_cfg {
        println!(
            "settings: commands={}, threshold={:.2}, blockWhilePlaying={}",
            v["commands"].as_str().unwrap_or("anyone"),
            v["threshold"].as_f64().unwrap_or(0.5),
            v["blockWhilePlaying"].as_bool().unwrap_or(true),
        );
    }
    0
}

fn cli_record(args: &[String]) -> i32 {
    let Some(out_str) = args.first().filter(|a| !a.starts_with('-')) else {
        eprintln!("usage: zora-listen voice record <out.wav> [--seconds 60]");
        return 2;
    };
    let seconds = flag(args, "--seconds")
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(60.0)
        .clamp(1.0, 600.0);
    let path = expand_tilde(out_str);
    install_cancel_handlers();
    println!(
        "recording to {} for up to {:.0} s; press Enter to stop",
        path.display(),
        seconds
    );
    let audio = match record_mic(seconds, None, false, false) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("zora voice record: {e}");
            return 1;
        }
    };
    if let Err(e) = write_wav_mono16k(&audio, &path) {
        eprintln!("zora voice record: {e}");
        return 1;
    }
    println!(
        "wrote {:.1} s to {}",
        audio.len() as f64 / RATE as f64,
        path.display()
    );
    0
}

fn cli_score(args: &[String]) -> i32 {
    let Some(path_str) = args.first().filter(|a| !a.starts_with('-')) else {
        eprintln!("usage: zora-listen voice score <audio.wav>");
        return 2;
    };
    let wav_path = expand_tilde(path_str);
    let input = match FileInput::open_wav(&wav_path) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("zora voice score: {e}");
            return 1;
        }
    };
    let Some(profile) = VoiceProfile::load() else {
        eprintln!("zora voice score: no voiceprint yet; run `zorad voice enroll`");
        return 1;
    };
    let mpath = model_path(&json!({}));
    let embedder = match Embedder::load(&mpath) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("zora voice score: {e}");
            return 1;
        }
    };
    let threshold = run_zorad(&["settings"])
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["voice"]["threshold"].as_f64())
        .unwrap_or(0.5) as f32;

    let samples = input.mono16k();
    println!("threshold {threshold:.2} (voice.threshold in the config)\n");

    // Transcribe with local Sherpa Zipformer when available so each spoken line is scored individually;
    // otherwise fall back to scoring 3 s windows directly across the file.
    if let Ok(mut rec) = crate::stt::Sherpa::load(&json!({})) {
        let emit_line = |start: u64, end: u64, text: &str| {
            let lo = (start.saturating_sub(RATE as u64 / 10) as usize).min(samples.len());
            let hi = ((end + RATE as u64 / 10) as usize).min(samples.len());
            let score = if hi > lo {
                embedder.score_against(&samples[lo..hi], &profile)
            } else {
                None
            };
            print_score_line(start as f64 / RATE as f64, score, threshold, text);
        };
        for chunk in samples.chunks(1600) {
            rec.accept(chunk);
            while let Some(u) = rec.endpoint() {
                emit_line(u.start, u.end, &u.text);
            }
        }
        if let Some(u) = rec.finish() {
            emit_line(u.start, u.end, &u.text);
        }
    } else {
        for w in windows(samples.len(), RATE as usize) {
            let score = embedder.score_against(&samples[w.clone()], &profile);
            let label = format!(
                "[{:.1}s..{:.1}s]",
                w.start as f64 / RATE as f64,
                w.end as f64 / RATE as f64
            );
            print_score_line(w.start as f64 / RATE as f64, score, threshold, &label);
        }
    }
    0
}

fn print_score_line(start_s: f64, score: Option<VoiceScore>, threshold: f32, text: &str) {
    let (who, nums) = match score {
        Some(v) => {
            let who = if v.min >= threshold {
                "me"
            } else if v.max < threshold {
                "them"
            } else {
                "mixed"
            };
            let nums = if (v.min - v.max).abs() < 0.005 {
                format!("{:.2}", v.min)
            } else {
                format!("{:.2}–{:.2}", v.min, v.max)
            };
            (who, nums)
        }
        None => ("?", "short".to_string()),
    };
    println!("{start_s:6.1}s  {who:<5} {nums:<11} {text}");
}

fn cli_forget(args: &[String]) -> i32 {
    let reset_mode = has_flag(args, "--reset-mode");
    let ppath = profile_path();
    let existed = ppath.exists();
    if existed && let Err(e) = std::fs::remove_file(&ppath) {
        eprintln!("zora voice forget: cannot remove {}: {e}", ppath.display());
        return 1;
    }
    if reset_mode {
        let patch = json!({"voice": {"commands": "anyone"}}).to_string();
        if let Err(e) = run_zorad(&["settings", "set", &patch]) {
            eprintln!("zora voice forget: removed voiceprint, but could not reset mode: {e}");
            return 1;
        }
        println!("voiceprint deleted and voice.commands reset to anyone.");
    } else if existed {
        println!(
            "voiceprint deleted. In owner mode no command runs until you enroll again (or switch to anyone)."
        );
    } else {
        println!("no voiceprint to delete.");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(secs: f64, amp: f32) -> Vec<f32> {
        let n = (secs * RATE as f64) as usize;
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 220.0 * i as f32 / RATE as f32).sin())
            .collect()
    }

    #[test]
    fn voiced_strips_silence_and_keeps_speech() {
        let mut audio = vec![0.0; RATE as usize]; // 1 s silence
        audio.extend(tone(2.0, 0.25)); // 2 s voiced
        audio.extend(vec![0.0005; RATE as usize]); // 1 s quiet noise
        let v = voiced(&audio);
        let secs = v.len() as f64 / RATE as f64;
        assert!((secs - 2.0).abs() < 0.05, "got {secs}s");

        let rms: Vec<f32> = audio
            .as_chunks::<{ RATE as usize / 10 }>()
            .0
            .iter()
            .map(|f| frame_rms(f))
            .collect();
        assert!((voiced_seconds_from_rms(&rms) - 2.0).abs() < 0.05);
    }

    #[test]
    fn voiced_strips_elevated_ambient_noise_floor_around_soft_speech() {
        // Condenser mic ambient floor (~0.0055 RMS) surrounding soft speech (~0.035 RMS):
        // previously `0.035 * 0.1 = 0.0035 < 0.0055`, leaking all 4 s of room hum into 3 s windows.
        let mut audio = tone(2.0, 0.0055 * 2.0f32.sqrt());
        audio.extend(tone(2.0, 0.035 * 2.0f32.sqrt()));
        audio.extend(tone(2.0, 0.0055 * 2.0f32.sqrt()));
        let v = voiced(&audio);
        let secs = v.len() as f64 / RATE as f64;
        assert!(
            (secs - 2.0).abs() < 0.15,
            "expected only ~2.0 s of speech kept, got {secs:.2} s"
        );
    }

    #[test]
    fn voiced_finds_short_speech_inside_long_noisy_segment() {
        // 1.5 s of speech inside 30 s of 0.005 RMS ambient room noise (< 5% speech):
        // raw p95 used to land in room noise and keep all 30 s.
        let mut audio = tone(14.0, 0.005 * 2.0f32.sqrt());
        audio.extend(tone(1.5, 0.04 * 2.0f32.sqrt()));
        audio.extend(tone(14.5, 0.005 * 2.0f32.sqrt()));
        let v = voiced(&audio);
        let secs = v.len() as f64 / RATE as f64;
        assert!(
            (secs - 1.5).abs() < 0.15,
            "expected ~1.5 s of speech kept, got {secs:.2} s"
        );
    }

    #[test]
    fn voiced_keeps_continuous_speech_without_pauses() {
        let speech = tone(3.0, 0.15);
        let v = voiced(&speech);
        let secs = v.len() as f64 / RATE as f64;
        assert!(
            (secs - 3.0).abs() < 0.05,
            "continuous speech must not be dropped, got {secs:.2} s"
        );
    }

    #[test]
    fn windows_splits_long_segments_and_merges_short_remainders() {
        let r = RATE as usize;
        assert_eq!(windows(2 * r, r), vec![0..2 * r]);
        assert_eq!(windows(4 * r, r), vec![0..4 * r]);
        assert_eq!(windows(5 * r, r), vec![0..3 * r, 3 * r..5 * r]);
        assert_eq!(
            windows(10 * r, r),
            vec![0..3 * r, 3 * r..6 * r, 6 * r..10 * r]
        );
    }

    #[test]
    fn calibration_computes_owner_embedding_and_clamped_threshold() {
        let speech = tone(18.0, 0.2);
        // Simulate slightly noisy unit embeddings around [1, 0, 0, 0].
        let mut step = 0usize;
        let cal = calibrate_with_embedder(&speech, &mut |_| {
            step += 1;
            let jitter = ((step % 5) as f32 - 2.0) * 0.15;
            normalize(&[1.0, jitter, 0.05, -0.05])
        })
        .unwrap();
        assert!((cal.seconds - 18.0).abs() < 0.05);
        assert!(cal.embedding[0] > 0.98);
        assert!(
            (0.20..=0.65).contains(&cal.threshold),
            "threshold={}",
            cal.threshold
        );
        assert!(cal.score_min <= cal.score_median && cal.score_median <= cal.score_max);
    }

    #[test]
    fn calibration_rejects_too_little_speech() {
        let short = tone(5.0, 0.2);
        let err = calibrate_with_embedder(&short, &mut |_| Ok(vec![1.0, 0.0])).unwrap_err();
        assert!(err.contains("at least 15"), "{err}");
    }

    #[test]
    fn voice_profile_roundtrips_with_private_permissions() {
        let dir = std::env::temp_dir().join(format!("zora-voice-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("owner.json");
        let p = VoiceProfile {
            model: MODEL_NAME.into(),
            embedding: vec![0.6, 0.8],
            seconds: 22.5,
            created: utc_now_rfc3339(),
        };
        p.save_to(&path).unwrap();
        let loaded = VoiceProfile::load_from(&path).unwrap();
        assert_eq!(loaded, p);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_scorer_retries_when_model_file_changes_after_initial_miss() {
        let dir = std::env::temp_dir().join(format!("zora-live-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let profile_path = dir.join("owner.json");
        let model_path = dir.join("model.onnx");
        let p = VoiceProfile {
            model: MODEL_NAME.into(),
            embedding: vec![0.6, 0.8],
            seconds: 20.0,
            created: utc_now_rfc3339(),
        };
        p.save_to(&profile_path).unwrap();

        // Model missing on initial load -> inactive, warned once.
        let mut scorer = LiveVoiceScorer::with_paths(model_path.clone(), profile_path);
        assert!(!scorer.active());
        assert!(scorer.warned_missing_model);
        let initial_model_stamp = scorer.last_model_stamp;
        assert!(initial_model_stamp.is_none());

        // Model file later appears -> model_stamp changes and refresh retries loading it.
        std::fs::write(&model_path, b"not-a-valid-onnx-yet").unwrap();
        scorer.refresh();
        assert!(scorer.last_model_stamp.is_some());
        // Model failed to parse, so warned_missing_model was cleared (not stuck on missing).
        assert!(!scorer.warned_missing_model);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stdin_poller_parses_finish_and_cancel_lines() {
        let mut p = StdinPoller::new(true);
        assert_eq!(p.consume_bytes(b"fin"), StdinEvent::None);
        assert_eq!(p.consume_bytes(b"ish\n"), StdinEvent::Finish);
        assert_eq!(p.consume_bytes(b"cancel\n"), StdinEvent::Cancel);
        assert_eq!(p.consume_bytes(b"\n"), StdinEvent::Finish);
    }
}
