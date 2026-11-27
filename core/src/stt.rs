//! Speech-to-text with a [whisper.cpp](https://github.com/ggml-org/whisper.cpp)
//! `whisper-server` sidecar on `127.0.0.1`, or a provider's Whisper
//! ([`crate::cloud`]), which answers the same way; when it hits its
//! provider's limits, a local model ([`Stt::with_fallback`]) transcribes
//! instead. On a Mac, NVIDIA's Parakeet (the meetings' model, on the Neural
//! Engine) can transcribe instead of Whisper: `yoru-audio listen` keeps it
//! loaded ([`SttEngine::Parakeet`]).
//!
//! [`Stt`] starts the server in the background with the model loaded, so the
//! first utterance doesn't wait for it, restarts it if it dies, and stops it
//! when dropped ([`crate::sidecar`]).
//!
//! With [`SttLanguage::Auto`] Whisper detects the language (10 out of 10
//! short commands right from the board's mic, 0.67–0.997); when it picks
//! neither Italian nor English, the utterance is decoded again in whichever
//! of the two it found more likely. Comparing the log probability of an
//! Italian and an English decoding doesn't work: Whisper forced into the
//! wrong language is often just as sure of itself.

use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use base64::Engine as _;
use serde_json::{Value, json};

use crate::cloud::{self, CloudError};
use crate::sidecar::{self, Process};
use crate::voice;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Which language to transcribe in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SttLanguage {
    /// Italian or English, whichever fits better.
    #[default]
    Auto,
    It,
    En,
}

impl SttLanguage {
    fn code(self) -> &'static str {
        match self {
            SttLanguage::Auto => "auto",
            SttLanguage::It => "it",
            SttLanguage::En => "en",
        }
    }
}

/// The languages [`SttLanguage::Auto`] settles on.
const LANGUAGES: [&str; 2] = ["it", "en"];

impl FromStr for SttLanguage {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(SttLanguage::Auto),
            "it" => Ok(SttLanguage::It),
            "en" => Ok(SttLanguage::En),
            _ => Err(format!("unknown language {s:?}: auto, it or en")),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SttConfig {
    pub engine: SttEngine,
    pub language: SttLanguage,
}

impl SttEngine {
    /// The local model's file.
    pub fn model_path(&self) -> Option<&Path> {
        match self {
            SttEngine::Local { model, .. } | SttEngine::Parakeet { model, .. } => Some(model),
            SttEngine::Cloud(_) => None,
        }
    }

    /// What it is, for a log: the model's path, or the cloud model's id.
    pub fn label(&self) -> String {
        match self {
            SttEngine::Local { model, .. } => model.display().to_string(),
            SttEngine::Parakeet { .. } => PARAKEET.to_string(),
            SttEngine::Cloud(client) => client.id(),
        }
    }
}

/// What transcribes.
#[derive(Debug, Clone, PartialEq)]
pub enum SttEngine {
    Local {
        /// The `whisper-server` binary.
        server: PathBuf,
        /// A ggml Whisper model (multilingual, e.g. `ggml-small.bin`).
        model: PathBuf,
    },
    /// Parakeet on the Neural Engine, through `yoru-audio listen` (macOS).
    Parakeet {
        /// The `yoru-audio` helper.
        helper: PathBuf,
        /// The model's folder ([`parakeet_dir`]).
        model: PathBuf,
    },
    /// A provider's Whisper, with its key.
    Cloud(cloud::Client),
}

/// What the settings call Parakeet, among the Whisper models' ids.
pub const PARAKEET: &str = "parakeet";
/// Parakeet's download, about (the folder FluidAudio fills).
pub const PARAKEET_BYTES: u64 = 632_000_000;

/// Where Parakeet is kept: `models/parakeet-ultra`, shared with the
/// meetings' transcripts.
pub fn parakeet_dir() -> Option<PathBuf> {
    models_dir().map(|d| d.join("parakeet-ultra"))
}

/// Parakeet is downloaded: the files FluidAudio looks for, without starting
/// the helper to ask it (the settings ask often).
pub fn parakeet_installed() -> bool {
    let Some(dir) = parakeet_dir() else { return false };
    ["Preprocessor.mlmodelc", "Encoder.mlmodelc", "Decoder.mlmodelc", "JointDecisionv3.mlmodelc", "parakeet_v3_vocab.json"].iter().all(|f| dir.join(f).exists())
}

/// Parakeet, when the helper is there (macOS) and the model downloaded.
pub fn parakeet() -> Result<SttEngine, String> {
    let helper = crate::sidecar::find_program("yoru-audio", "YORU_AUDIO").ok_or("Parakeet runs only on a Mac, with yoru-audio")?;
    if !parakeet_installed() {
        return Err("Parakeet isn't downloaded yet".into());
    }
    Ok(SttEngine::Parakeet { helper, model: parakeet_dir().ok_or("no data folder for the models")? })
}

/// Where Whisper models are kept: `models/` in the data folder.
pub fn models_dir() -> Option<PathBuf> {
    crate::paths::data_dir().map(|d| d.join("models"))
}

/// The local model to transcribe in a cloud model's place when it hits its
/// limits: the default one if it's downloaded, else any that is; `None`
/// without `whisper-server` or a model.
pub fn local_fallback() -> Option<SttEngine> {
    use crate::models::{Kind, Model};
    let server = find_server()?;
    let installed = || Model::of_kind(Kind::Whisper).filter(|m| m.is_installed());
    let model = installed().find(|m| m.id == crate::models::DEFAULT_MODEL).or_else(|| installed().next())?;
    Some(SttEngine::Local { server, model: model.path()? })
}

/// `whisper-server`: `YORU_WHISPER_SERVER`, the one the app ships, or
/// one on the PATH (see [`crate::sidecar::find_program`]).
pub fn find_server() -> Option<PathBuf> {
    crate::sidecar::find_program("whisper-server", "YORU_WHISPER_SERVER")
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transcript {
    pub text: String,
    /// `it` or `en`.
    pub language: String,
    /// Token-weighted average log probability of the decoding (closer to 0 is surer).
    pub logprob: f64,
    /// Time spent transcribing.
    pub elapsed_ms: u64,
}

#[derive(Debug)]
pub enum SttError {
    /// The server couldn't be started, or died and couldn't be restarted.
    Server(String),
    Io(io::Error),
    /// The server answered something unexpected.
    Invalid(String),
    Cloud(CloudError),
}

impl fmt::Display for SttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SttError::Server(why) => write!(f, "speech-to-text: {why}"),
            SttError::Io(e) => write!(f, "speech-to-text: {e}"),
            SttError::Invalid(why) => write!(f, "speech-to-text: {why}"),
            SttError::Cloud(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for SttError {}

impl From<io::Error> for SttError {
    fn from(e: io::Error) -> Self {
        SttError::Io(e)
    }
}

/// The sidecar. Shared between connections: it outlives a board reconnect.
pub struct Stt {
    config: SttConfig,
    /// A local [`SttEngine`] for when a cloud model hits its limits.
    fallback: Option<SttEngine>,
    /// Keep the local server running, a cloud model's fallback's too.
    warm: AtomicBool,
    server: Mutex<Option<Process>>,
    /// Parakeet's helper, with the model loaded.
    listener: Mutex<Option<Listener>>,
}

impl Stt {
    pub fn new(config: SttConfig) -> Self {
        Self { config, fallback: None, warm: AtomicBool::new(false), server: Mutex::new(None), listener: Mutex::new(None) }
    }

    /// With `fallback` transcribing when a cloud model hits its limits (see
    /// [`local_fallback`]). Its server only starts when it's needed, unless
    /// [`Stt::kept_warm`].
    pub fn with_fallback(mut self, fallback: Option<SttEngine>) -> Self {
        let cloud = matches!(self.config.engine, SttEngine::Cloud(_));
        self.fallback = fallback.filter(|f| cloud && matches!(f, SttEngine::Local { .. }));
        self
    }

    /// Keep the local server loaded: started by [`Stt::warm_up`] even as a
    /// cloud model's fallback, and again by [`Stt::rewarm`] if it died.
    pub fn kept_warm(mut self, on: bool) -> Self {
        self.warm = AtomicBool::new(on);
        self
    }

    pub fn is_kept_warm(&self) -> bool {
        self.warm.load(Ordering::Relaxed)
    }

    pub fn config(&self) -> &SttConfig {
        &self.config
    }

    /// Stop the server now, even while others still hold this [`Stt`] (an
    /// utterance being transcribed); the next request would start it again
    /// (but not [`keep_warm`](crate::keep_warm)).
    pub fn shutdown(&self) {
        self.warm.store(false, Ordering::Relaxed);
        self.server.lock().unwrap().take();
        self.listener.lock().unwrap().take();
    }

    /// Start the server now (it takes a few seconds to load the model); for
    /// a cloud model, check its key, and start its fallback's when
    /// [`Stt::kept_warm`].
    pub fn warm_up(&self) -> Result<(), SttError> {
        match &self.config.engine {
            SttEngine::Local { .. } => self.addr().map(|_| ()),
            SttEngine::Parakeet { .. } => self.with_listener(|_| Ok(())),
            SttEngine::Cloud(client) => {
                // A fallback that won't start is no reason to give up a cloud model that works.
                let _ = self.rewarm();
                client.check().map_err(SttError::Cloud)
            }
        }
    }

    /// When [`Stt::kept_warm`], start the local server if it isn't running.
    pub fn rewarm(&self) -> Result<(), SttError> {
        if !self.is_kept_warm() {
            return Ok(());
        }
        match self.config.engine {
            SttEngine::Parakeet { .. } => self.with_listener(|_| Ok(())),
            SttEngine::Local { .. } => self.addr().map(|_| ()),
            SttEngine::Cloud(_) if self.fallback.is_some() => self.addr().map(|_| ()),
            SttEngine::Cloud(_) => Ok(()),
        }
    }

    /// Transcribe 16 kHz mono samples.
    pub fn transcribe(&self, samples: &[i16]) -> Result<Transcript, SttError> {
        let started = Instant::now();
        if let SttEngine::Parakeet { .. } = self.config.engine {
            let mut t = self.transcribe_parakeet(samples)?;
            t.elapsed_ms = started.elapsed().as_millis() as u64;
            return Ok(t);
        }
        let wav = voice::wav(samples, voice::SAMPLE_RATE);
        let lang = self.config.language.code();
        let reply = self.request(&wav, lang)?;
        let mut t = parse_reply(&reply)?;
        if !LANGUAGES.contains(&t.language.as_str()) {
            let probs = &reply["language_probabilities"];
            let p = |l: &str| probs[l].as_f64().unwrap_or(0.0);
            let lang = if p("en") > p("it") { "en" } else { "it" };
            t = parse_reply(&self.request(&wav, lang)?)?;
        }
        t.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(t)
    }

    fn request(&self, wav: &[u8], lang: &str) -> Result<Value, SttError> {
        let prompt = vocabulary_prompt(lang);
        if let SttEngine::Cloud(client) = &self.config.engine {
            match client.transcribe(wav, (lang != "auto").then_some(lang), &prompt) {
                Err(e) if e.is_limit() && self.fallback.is_some() => {}
                reply => return reply.map_err(SttError::Cloud),
            }
        }
        let fields = [("language", lang), ("response_format", "verbose_json"), ("temperature", "0"), ("prompt", &prompt)];
        let (content_type, body) = multipart(wav, &fields)?;
        // A server that died since the last request gets one restart.
        for attempt in 0..2 {
            let addr = self.addr()?;
            match sidecar::post(addr, "/inference", &content_type, &body, REQUEST_TIMEOUT) {
                Ok(body) => return serde_json::from_slice(&body).map_err(|e| SttError::Invalid(e.to_string())),
                Err(e) if attempt == 0 && matches!(e.kind(), io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset) => {
                    self.server.lock().unwrap().take();
                }
                Err(e) => return Err(e.into()),
            }
        }
        unreachable!()
    }

    /// Parakeet's words. It doesn't say the language: the one set, else
    /// the one the words look like.
    fn transcribe_parakeet(&self, samples: &[i16]) -> Result<Transcript, SttError> {
        let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let set = match self.config.language {
            SttLanguage::Auto => None,
            l => Some(l.code()),
        };
        let mut request = json!({"pcm": base64::engine::general_purpose::STANDARD.encode(pcm)});
        if let Some(l) = set {
            request["language"] = l.into();
        }
        let reply = self.with_listener(|l| l.ask(&request))?;
        let text = reply["text"].as_str().unwrap_or_default().trim().to_string();
        let confidence = reply["confidence"].as_f64().unwrap_or(0.0);
        let language = set.unwrap_or_else(|| guess_language(&text)).to_string();
        // Its confidence (0–1) as a log probability, as Whisper's: below
        // e⁻¹ (0.37) reads as unsure, as Whisper's -1.
        Ok(Transcript { text, language, logprob: confidence.max(1e-6).ln(), elapsed_ms: 0 })
    }

    /// Run `f` on Parakeet's helper, starting it if needed; one that died
    /// since the last utterance is started again once.
    fn with_listener<T>(&self, f: impl Fn(&mut Listener) -> Result<T, SttError>) -> Result<T, SttError> {
        let SttEngine::Parakeet { helper, model } = &self.config.engine else { return Err(SttError::Server("not Parakeet".into())) };
        let mut listener = self.listener.lock().unwrap();
        for attempt in 0..2 {
            if listener.as_mut().is_none_or(|l| !l.is_running()) {
                *listener = Some(Listener::start(helper, model)?);
            }
            match f(listener.as_mut().unwrap()) {
                Err(SttError::Server(_)) if attempt == 0 && listener.as_mut().is_some_and(|l| !l.is_running()) => *listener = None,
                Err(e) => {
                    // Stuck or dead: the next utterance starts it again.
                    if matches!(e, SttError::Server(_)) {
                        *listener = None;
                    }
                    return Err(e);
                }
                ok => return ok,
            }
        }
        unreachable!()
    }

    /// The running server's address, starting it if needed.
    fn addr(&self) -> Result<SocketAddr, SttError> {
        let mut server = self.server.lock().unwrap();
        if let Some(s) = server.as_mut() {
            if s.is_running() {
                return Ok(s.addr);
            }
            *server = None;
        }
        // A cloud model's fallback, while it's limited.
        let engine = if let SttEngine::Cloud(_) = &self.config.engine { self.fallback.as_ref() } else { Some(&self.config.engine) };
        let Some(SttEngine::Local { server: program, model }) = engine else { return Err(SttError::Server("a cloud model has no server".into())) };
        let s = start(program, model)?;
        let addr = s.addr;
        *server = Some(s);
        Ok(addr)
    }
}

impl fmt::Debug for Stt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stt").field("config", &self.config).finish_non_exhaustive()
    }
}

/// `yoru-audio listen`: Parakeet loaded, one utterance at a time.
struct Listener {
    child: Child,
    stdin: ChildStdin,
    /// Its events, read on their own thread so a wait can time out.
    events: Receiver<Value>,
}

impl Listener {
    fn start(helper: &Path, model: &Path) -> Result<Self, SttError> {
        let mut child = Command::new(helper).arg("listen").arg("--model").arg(model).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let stdin = child.stdin.take().ok_or_else(|| SttError::Server("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or_else(|| SttError::Server("no stdout".into()))?;
        let (tx, events) = mpsc::channel();
        std::thread::Builder::new().name("yoru-parakeet".into()).spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if let Ok(event) = serde_json::from_str::<Value>(&line)
                    && tx.send(event).is_err()
                {
                    break;
                }
            }
        })?;
        let listener = Self { child, stdin, events };
        // The first load compiles the model for the Neural Engine: tens of seconds.
        match listener.next(STARTUP_TIMEOUT)? {
            e if e["event"] == "ready" => Ok(listener),
            e => Err(SttError::Server(format!("Parakeet didn't start: {}", e["message"].as_str().unwrap_or("no reason")))),
        }
    }

    fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn next(&self, wait: Duration) -> Result<Value, SttError> {
        self.events.recv_timeout(wait).map_err(|e| SttError::Server(if e == mpsc::RecvTimeoutError::Timeout { "Parakeet didn't answer".into() } else { "Parakeet stopped".into() }))
    }

    /// One utterance, its `text` event back.
    fn ask(&mut self, request: &Value) -> Result<Value, SttError> {
        // An answer left over from a request that timed out isn't this one's.
        while self.events.try_recv().is_ok() {}
        writeln!(self.stdin, "{request}").map_err(|e| SttError::Server(e.to_string()))?;
        let reply = self.next(REQUEST_TIMEOUT)?;
        match reply["event"].as_str() {
            Some("text") => Ok(reply),
            _ => Err(SttError::Invalid(reply["message"].as_str().unwrap_or("Parakeet failed").to_string())),
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Italian or English, from the words: the one more of its common words
/// say; Italian when neither does (the user's language).
fn guess_language(text: &str) -> &'static str {
    const IT: &[&str] = &["il", "lo", "la", "i", "gli", "le", "un", "una", "di", "che", "e", "è", "non", "per", "con", "mi", "ti", "si", "del", "della", "sono", "cosa", "come", "quanto", "quando", "dove", "perché", "ciao", "grazie", "sì", "anche", "questo", "questa", "fammi", "dimmi", "puoi", "hai", "ho", "c'è", "al", "alle", "nel", "su", "ma", "più", "oggi", "domani"];
    const EN: &[&str] = &["the", "a", "an", "of", "to", "and", "is", "are", "what", "how", "when", "where", "why", "you", "your", "me", "my", "it", "this", "that", "can", "could", "please", "thanks", "thank", "yes", "no", "do", "does", "set", "for", "with", "on", "in", "at", "today", "tomorrow", "i", "i'm", "what's", "tell"];
    let (mut it, mut en) = (0, 0);
    for word in text.split(|c: char| !(c.is_alphanumeric() || c == '\'')).filter(|w| !w.is_empty()) {
        let word = word.to_lowercase();
        it += IT.contains(&word.as_str()) as u32;
        en += EN.contains(&word.as_str()) as u32;
    }
    if en > it { "en" } else { "it" }
}

fn start(server: &Path, model: &Path) -> Result<Process, SttError> {
    if !model.is_file() {
        return Err(SttError::Server(format!("no model at {}", model.display())));
    }
    let mut cmd = Command::new(server);
    cmd.arg("--model").arg(model).args(["--language", "auto"]);
    // Its log goes next to the models, for when it won't start. The pid file
    // lets the next host stop one a killed host left running.
    let dir = models_dir();
    let (pid_file, log) = (dir.as_ref().map(|d| d.join("whisper-server.pid")), dir.as_ref().map(|d| d.join("whisper-server.log")));
    Process::start(cmd, "whisper-server", pid_file, log, STARTUP_TIMEOUT).map_err(SttError::Server)
}

/// A multipart form with the fields and the WAV as `file`.
pub(crate) fn multipart(wav: &[u8], fields: &[(&str, &str)]) -> io::Result<(String, Vec<u8>)> {
    let boundary = "yoru-7b3f9c2e";
    let mut body = Vec::with_capacity(wav.len() + 1024);
    for (name, value) in fields {
        write!(body, "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")?;
    }
    write!(body, "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"utterance.wav\"\r\nContent-Type: audio/wav\r\n\r\n")?;
    body.extend_from_slice(wav);
    write!(body, "\r\n--{boundary}--\r\n")?;
    Ok((format!("multipart/form-data; boundary={boundary}"), body))
}

/// Words the commands use, so Whisper spells them the way the tools do. In
/// the language decoded: a prompt in the other one drags the text into it,
/// so while detecting only the names, which belong to neither.
fn vocabulary_prompt(lang: &str) -> String {
    match lang {
        "it" => "Yoru. Email, calendario, promemoria, timer.".into(),
        "en" => "Yoru. Email, calendar, reminders, timers.".into(),
        _ => "Yoru.".into(),
    }
}

/// `verbose_json` from whisper-server → a transcript.
fn parse_reply(reply: &Value) -> Result<Transcript, SttError> {
    if let Some(err) = reply.get("error") {
        return Err(SttError::Invalid(err.to_string()));
    }
    let text = reply["text"].as_str().ok_or_else(|| SttError::Invalid("no text".into()))?;
    let (mut sum, mut tokens) = (0.0, 0usize);
    for seg in reply["segments"].as_array().into_iter().flatten() {
        let n = seg["tokens"].as_array().map_or(1, |t| t.len().max(1));
        sum += seg["avg_logprob"].as_f64().unwrap_or(-10.0) * n as f64;
        tokens += n;
    }
    Ok(Transcript {
        text: text.trim().to_string(),
        language: language_code(reply["language"].as_str().unwrap_or("")),
        logprob: if tokens > 0 { sum / tokens as f64 } else { f64::NEG_INFINITY },
        elapsed_ms: 0,
    })
}

/// whisper-server names the language (`italian`, a provider maybe
/// `Italian`); the code (`it`) is shorter.
fn language_code(name: &str) -> String {
    let name = name.to_lowercase();
    match name.as_str() {
        "italian" => "it".to_string(),
        "english" => "en".to_string(),
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guesses_the_language_of_parakeets_words() {
        assert_eq!(guess_language("Ci sono per caso timer impostati?"), "it");
        assert_eq!(guess_language("Tre minuti."), "it");
        assert_eq!(guess_language("What's the weather like today?"), "en");
        assert_eq!(guess_language("Set a timer for five minutes"), "en");
    }

    #[test]
    fn weights_logprob_by_tokens() {
        let reply = json!({"text": " ciao ", "language": "italian", "segments": [
            {"avg_logprob": -0.2, "tokens": [1, 2, 3]},
            {"avg_logprob": 0.0, "tokens": [4]},
        ]});
        let t = parse_reply(&reply).unwrap();
        assert_eq!(t.text, "ciao");
        assert_eq!(t.language, "it");
        assert!((t.logprob - -0.15).abs() < 1e-9);
    }
}
