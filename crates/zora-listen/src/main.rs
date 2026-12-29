//! The `transcript` plugin: local speech to text (sherpa-onnx by default, or an OpenAI-compatible
//! HTTP transcription endpoint such as Voxtype or whisper.cpp server). No audio is stored on disk.

#[cfg(any(target_os = "linux", windows))]
mod capture;
mod openai;
#[cfg(any(target_os = "linux", windows))]
mod stt;
#[cfg(any(target_os = "linux", windows))]
mod voice;

use std::path::PathBuf;
use zora_plugin::listen::{FileInput, ScriptedRecognizer, run_listen_plugin};

const USAGE: &str = "usage: zora-listen [--file <wav>] [--fake-stt <script>]
       zora-listen setup [--force]       download the speech model (about 130 MB, once)
       zora-listen prune                 remove older model versions (run while Zora is stopped)
       zora-listen transcribe <wav>      print what the model hears in a WAV file
       zora-listen voice <command>       owner voice verification (setup|enroll|status|score|record|forget)

With no arguments it is a zorad plugin (docs/protocol.md) that listens to the default microphone.
--file plays a WAV file instead of the microphone, in real time. --fake-stt (tests only) replaces the
model: each stretch of sound becomes the next line of the script.";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{USAGE}");
            0
        }
        Some("setup") => native::setup(args.iter().any(|a| a == "--force")),
        Some("prune") => native::prune(),
        Some("transcribe") => match args.get(1) {
            Some(f) => native::transcribe(&PathBuf::from(f)),
            None => {
                eprintln!("{USAGE}");
                2
            }
        },
        Some("voice") => native::voice(&args[1..]),
        _ => plugin(&args),
    };
    std::process::exit(code);
}

fn plugin(args: &[String]) -> i32 {
    let file = flag(args, "--file").map(PathBuf::from);
    let fake = flag(args, "--fake-stt").map(PathBuf::from);
    let input = match &file {
        Some(f) => match FileInput::open_wav(f) {
            Ok(i) => Some(i),
            Err(e) => {
                eprintln!("zora-listen: {e}");
                return 1;
            }
        },
        None => None,
    };
    match (input, fake) {
        (Some(input), Some(script)) => {
            let lines = match std::fs::read_to_string(&script) {
                Ok(s) => s.lines().map(String::from).collect::<Vec<_>>(),
                Err(e) => {
                    eprintln!("zora-listen: {}: {e}", script.display());
                    return 1;
                }
            };
            run_listen_plugin(move || input, move |_| Ok(ScriptedRecognizer::new(lines)))
        }
        (input, None) => native::run(input),
        (None, Some(_)) => {
            eprintln!("zora-listen: --fake-stt needs --file");
            2
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
mod native {
    use crate::capture::CpalInput;
    use crate::openai::OpenAiRecognizer;
    use crate::stt::{self, Sherpa};
    use crate::voice::{self, LiveVoiceScorer};
    use serde_json::{Value, json};
    use std::path::Path;
    use zora_plugin::listen::{
        FileInput, Recognizer, Utterance, VoiceScorer, run_listen_plugin_with_voice,
    };

    enum BackendRecognizer {
        Sherpa(Sherpa),
        OpenAi(Box<OpenAiRecognizer>),
    }

    impl Recognizer for BackendRecognizer {
        fn accept(&mut self, samples: &[f32]) {
            match self {
                Self::Sherpa(r) => r.accept(samples),
                Self::OpenAi(r) => r.accept(samples),
            }
        }
        fn partial(&mut self) -> String {
            match self {
                Self::Sherpa(r) => r.partial(),
                Self::OpenAi(r) => r.partial(),
            }
        }
        fn endpoint(&mut self) -> Option<Utterance> {
            match self {
                Self::Sherpa(r) => r.endpoint(),
                Self::OpenAi(r) => r.endpoint(),
            }
        }
        fn finish(&mut self) -> Option<Utterance> {
            match self {
                Self::Sherpa(r) => r.finish(),
                Self::OpenAi(r) => r.finish(),
            }
        }
        fn reset(&mut self) {
            match self {
                Self::Sherpa(r) => r.reset(),
                Self::OpenAi(r) => r.reset(),
            }
        }
    }

    fn load_recognizer(cfg: &Value) -> Result<BackendRecognizer, String> {
        let backend = cfg["backend"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_url = cfg["url"]
            .as_str()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        match backend {
            Some("openai") => Ok(BackendRecognizer::OpenAi(Box::new(OpenAiRecognizer::load(
                cfg,
            )?))),
            Some("sherpa") => Ok(BackendRecognizer::Sherpa(Sherpa::load(cfg)?)),
            None if has_url => Ok(BackendRecognizer::OpenAi(Box::new(OpenAiRecognizer::load(
                cfg,
            )?))),
            None => Ok(BackendRecognizer::Sherpa(Sherpa::load(cfg)?)),
            Some(other) => Err(format!(
                "unknown zora-listen backend {other:?} (expected \"sherpa\" or \"openai\")"
            )),
        }
    }

    fn make_voice(cfg: &Value) -> Option<Box<dyn VoiceScorer>> {
        Some(Box::new(LiveVoiceScorer::new(cfg)))
    }

    pub fn run(file: Option<FileInput>) -> i32 {
        match file {
            Some(input) => run_listen_plugin_with_voice(move || input, load_recognizer, make_voice),
            None => run_listen_plugin_with_voice(CpalInput::default, load_recognizer, make_voice),
        }
    }

    pub fn voice(args: &[String]) -> i32 {
        voice::run_cli(args)
    }

    pub fn prune() -> i32 {
        match stt::prune(&json!({})) {
            Ok(n) => {
                println!("removed {n} older model version(s)");
                0
            }
            Err(e) => {
                eprintln!("zora-listen prune: {e}");
                1
            }
        }
    }

    pub fn setup(force: bool) -> i32 {
        match stt::setup(&json!({}), force) {
            Ok(dir) => {
                println!("speech model ready in {}", dir.display());
                0
            }
            Err(e) => {
                eprintln!("zora-listen setup: {e}");
                1
            }
        }
    }

    pub fn transcribe(path: &Path) -> i32 {
        let input = match FileInput::open_wav(path) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("zora-listen: {e}");
                return 1;
            }
        };
        let mut rec = match Sherpa::load(&json!({})) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("zora-listen: {e}");
                return 1;
            }
        };
        let samples = input.mono16k();
        let secs = |n: u64| n as f64 / 16_000.0;
        for chunk in samples.chunks(1600) {
            rec.accept(chunk);
            while let Some(u) = rec.endpoint() {
                println!("{:7.2} {:7.2}  {}", secs(u.start), secs(u.end), u.text);
            }
        }
        if let Some(u) = rec.finish() {
            println!("{:7.2} {:7.2}  {}", secs(u.start), secs(u.end), u.text);
        }
        0
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod native {
    use std::path::Path;
    use zora_plugin::listen::FileInput;

    const ONLY: &str = "zora-listen: the microphone and speech model need Linux or Windows; elsewhere only --file with --fake-stt works";

    pub fn run(_: Option<FileInput>) -> i32 {
        eprintln!("{ONLY}");
        1
    }
    pub fn prune() -> i32 {
        eprintln!("{ONLY}");
        1
    }
    pub fn setup(_: bool) -> i32 {
        eprintln!("{ONLY}");
        1
    }
    pub fn transcribe(_: &Path) -> i32 {
        eprintln!("{ONLY}");
        1
    }
    pub fn voice(_: &[String]) -> i32 {
        eprintln!("{ONLY}");
        1
    }
}
