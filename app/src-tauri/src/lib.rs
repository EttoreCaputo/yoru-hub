//! Tauri shell around `yoru-core`: Yoru, the personal assistant with a body
//! on the desk. The bridge (a [`BoardManager`]) keeps the board connected on
//! its own thread for the whole life of the process; every event it raises
//! is kept here (so a freshly loaded webview can catch up) and forwarded to
//! the UI as `bridge` (and `manager`).
//!
//! The assistant ([`Assistant`]) answers what the board hears and what is
//! typed in the window, and keeps the inbox (sent to the UI as `inbox`), the
//! conversation (`chat`) and the memory; the scheduler runs the watchers and
//! the scheduled tasks on a thread of its own (`schedule` events). The
//! connectors (the user's services, over MCP with OAuth) give it tools.
//!
//! Closing the window only hides it; the tray icon brings it back or quits, and
//! launching the app again shows the running instance, unless a newer build
//! was installed meanwhile: then that one takes over (see `instances`).
//!
//! Identifying and flashing the board go through esptool, which the app sets
//! up by itself on first use (Python + virtualenv in its data folder); the
//! session on that port is paused meanwhile so esptool can own it.
//!
//! Voice (opt-in): what the board hears after its wake word is transcribed
//! by a whisper.cpp `whisper-server` sidecar (or a cloud model), answered by
//! the assistant (or, without an Anthropic key, a local language model) and
//! said through the board's speaker by Piper (or a cloud voice).
//!
//! The same binary with `--mcp` is an MCP server for any MCP client, Claude
//! Code and Claude Desktop among them (`yoru_core::mcp`); the app can add it
//! to Claude Code's config (`yoru_core::claude::mcpconfig`). It reaches the board through this app's
//! [`Hub`], which lives as long as the app, across bridge restarts.

mod assistant;
mod backup;
mod folders;
#[cfg(target_os = "macos")]
mod icloud;
mod instances;
mod login;
mod meeting_watch;
mod meetings;
mod notch;

mod permissions;
mod pocket;
mod guide_box;
mod rec_pill;

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use yoru_core::intent::IntentModel;
use yoru_core::turn::SmartTurn;
use yoru_core::claude::mcpconfig;
use yoru_core::flasher::setup;
use yoru_core::hardware::{self, Hardware, Recommendation};
use yoru_core::cloud::elevenlabs::{self, AccountVoice};
use yoru_core::cloud::{self, CloudError, CloudRef, KeySource, Provider};
use yoru_core::llm::{self, Llm, LlmConfig, LocalLlm};
use yoru_core::models::{self, Kind, Model};
use yoru_core::ota;
use yoru_core::pointer;
use yoru_core::spoken;
use yoru_core::stt::{self, Stt, SttConfig, SttEngine, SttLanguage, Transcript};
use yoru_core::tts::{self, Engine, Tts, TtsConfig};
use yoru_core::timers::{self, Pomodoro, TimerInfo, Timers};
use yoru_core::voice::{self, Spoken, VoiceConfig};
use yoru_core::assistant::watchers::Watchers;
use yoru_core::assistant::{self as assistant_mod, Assistant, Confirmation, Confirmations};
use yoru_core::{
    Agent, Board, BoardFirmware, BoardKind, BridgeConfig, BridgeEvent, ChipInfo, Esptool, FlashEvent, Hub, HubStatus, ImageInfo, Manager as BoardManager, ManagerEvent, PortInfo, Snapshot,
    Transport, firmware, keep_warm, mcp, serial, wifi,
};
use serde::{Deserialize, Serialize};
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};

const LOG_LINES: usize = 300;
const TRANSCRIPTS: usize = 50;
const TRAY_ID: &str = "main";
/// Each board's merged firmware image, shipped inside the app: copied into
/// `firmware/<kind>/` from the board's own repository (`tools/fetch_firmware.sh`).
const FIRMWARE_YORU: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../firmware/yoru/merged-binary.bin"));

/// The firmware image the app flashes on a `kind` board.
fn firmware_for(kind: BoardKind) -> &'static [u8] {
    match kind {
        BoardKind::Yoru => FIRMWARE_YORU,
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Settings {
    /// `None` auto-detects the board.
    port: Option<String>,
    /// USB, WiFi, or USB when plugged in and WiFi otherwise.
    #[serde(default)]
    transport: Transport,
    /// The id of the board that says timers and urgent notifications, and that the UI and hub
    /// clients reach when several could.
    #[serde(default)]
    primary: Option<String>,
    /// The names given to the boards, by id.
    #[serde(default)]
    names: BTreeMap<String, String>,
    #[serde(default)]
    voice: VoiceSettings,
    /// Yoru's eyes look about on their own instead of at the mouse pointer.
    #[serde(default)]
    ignore_pointer: bool,
    /// The app's language (`en`, `it`); `None` follows the system's.
    #[serde(default)]
    ui_language: Option<String>,
    /// The first-run setup is behind us: done, skipped, or not needed.
    #[serde(default)]
    onboarding_done: bool,
    /// The last version of the tour seen (or declined): a newer one offers its new steps.
    #[serde(default)]
    tour_version: u32,
    /// Yoru in the Mac's notch too (docs/notch.md).
    #[serde(default)]
    notch: bool,
    /// No Yoru in the menu bar.
    #[serde(default)]
    hide_menu_bar_icon: bool,
    /// The Dock icon stays while the window is closed; by default it goes
    /// with the window, and Yoru lives in the menu bar.
    #[serde(default)]
    dock_in_background: bool,
    /// Sync with the other Macs through iCloud (docs/icloud.md); off until
    /// the user turns it on.
    #[serde(default)]
    icloud: bool,
    /// Meetings go to iCloud with their text only, not their audio.
    #[serde(default)]
    icloud_text_only: bool,
    /// Yoru was added to the login items once (src/login.rs); after that
    /// only the toggle changes them.
    #[serde(default)]
    login_item_set: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct VoiceSettings {
    /// Transcribe what the board hears. Off until the person turns it on.
    enabled: bool,
    /// A `models::MODELS` id, or a cloud model's (`groq:whisper-large-v3`).
    model: String,
    language: SttLanguage,
    /// Keep each utterance as a WAV file (`voice/` in the data folder).
    keep_recordings: bool,
    /// Answer out loud through the board's speaker.
    speak: bool,
    /// After a spoken answer, the board listens a few seconds more without
    /// the wake word. The board's only: the notch never keeps listening.
    /// Off until turned on (it was `follow_up`, on, and for the notch too).
    board_follow_up: bool,
    /// What tells a goodbye in a follow-up: `""` for a fixed list of
    /// phrases, or a `models::MODELS` id of kind `intent` (EmbeddingGemma).
    intent_model: String,
    /// What judges that a sentence is finished: `""` for the board's own
    /// pause, or a `models::MODELS` id of kind `turn` (Smart Turn).
    turn_model: String,
    /// Keep the downloaded models loaded, those standing in for cloud ones
    /// too, and start again any that stops: the first answer doesn't wait.
    keep_warm: bool,
    /// Voice by language (`it`, `en`): `models::MODELS` ids, or cloud ones.
    voices: BTreeMap<String, String>,
    /// Understand commands with a local language model; without it, a few
    /// fixed phrases.
    llm: bool,
    /// A `models::MODELS` id of kind `llm`, or a cloud model's.
    llm_model: String,
    /// Answer with Gemini Live in this Google voice (`cloud::live::VOICES`):
    /// it hears and speaks itself. `""`: off, the models above answer.
    live: String,
    /// Gemini Live's model (`cloud::live::CHOICES`); `""`: the first with
    /// free use left.
    live_model: String,
}

/// This computer and the models for it, with what llama-server says it can
/// run on once [`check_hardware`] has asked it; until then without.
fn hardware() -> (Hardware, Recommendation) {
    let hw = CHECKED.get().cloned().unwrap_or_else(Hardware::detect_quick);
    let rec = hardware::recommend(&hw);
    (hw, rec)
}

static CHECKED: OnceLock<Hardware> = OnceLock::new();

/// Ask llama-server for its devices in the background: the first time on a
/// Mac it takes seconds.
fn check_hardware() {
    let _ = thread::Builder::new().name("yoru-hardware".into()).spawn(|| {
        let _ = CHECKED.set(Hardware::detect());
    });
}

impl Default for VoiceSettings {
    fn default() -> Self {
        let (_, rec) = hardware();
        let voices = ["it", "en"].into_iter().filter_map(|l| models::default_voice(l).map(|v| (l.to_string(), v.to_string()))).collect();
        Self {
            enabled: false,
            model: rec.whisper.into(),
            language: SttLanguage::Auto,
            keep_recordings: false,
            speak: true,
            board_follow_up: false,
            intent_model: String::new(),
            turn_model: String::new(),
            keep_warm: true,
            voices,
            llm: rec.llm.is_some(),
            llm_model: rec.llm.unwrap_or(models::DEFAULT_LLM).into(),
            live: String::new(),
            live_model: String::new(),
        }
    }
}

/// What the host did about a transcript.
#[derive(Clone, Serialize)]
struct ReplyEntry {
    text: String,
    actions: Vec<String>,
    understood: bool,
    /// `llm` or `rules`.
    by: String,
}

/// One line of the Voice tab's log.
#[derive(Clone, Serialize)]
struct TranscriptEntry {
    id: u8,
    /// Unix time in ms.
    at: u64,
    /// `None`: Whisper heard no words.
    transcript: Option<Transcript>,
    reply: Option<ReplyEntry>,
    spoken: Option<Spoken>,
}

#[derive(Default)]
struct Link {
    kind: &'static str,
    /// What the session opened (a serial port, or `wifi:<id>`); `None` for the host's.
    target: Option<String>,
    /// The board's id and kind, once its `hello` said.
    id: Option<String>,
    board_kind: Option<BoardKind>,
    port: Option<String>,
    message: Option<String>,
    last: Option<Snapshot>,
    sent: Option<Snapshot>,
    sent_at: Option<Instant>,
    connected_at: Option<Instant>,
    /// What the board said it runs, since it connected.
    firmware: Option<BoardFirmware>,
    logs: VecDeque<String>,
    /// What the board's voice overlay shows (`idle` until it says otherwise).
    voice: Option<String>,
    transcripts: VecDeque<TranscriptEntry>,
}

impl Link {
    fn record(&mut self, event: &BridgeEvent) {
        match event {
            BridgeEvent::Waiting { reason } => {
                self.kind = "searching";
                self.message = Some(reason.clone());
            }
            BridgeEvent::Connected { port } => {
                self.kind = "connected";
                self.port = Some(port.clone());
                self.message = None;
                self.sent = None;
                self.firmware = None;
                self.voice = None;
                self.connected_at = Some(Instant::now());
            }
            BridgeEvent::Snapshot { snapshot, sent } => {
                self.last = Some(snapshot.clone());
                if *sent {
                    self.sent = Some(snapshot.clone());
                    self.sent_at = Some(Instant::now());
                }
            }
            BridgeEvent::BoardLog { line } => {
                if self.logs.len() == LOG_LINES {
                    self.logs.pop_front();
                }
                self.logs.push_back(line.clone());
            }
            BridgeEvent::Firmware { firmware } => self.firmware = Some(firmware.clone()),
            // `AppState` keeps the timers; the assistant, the inbox.
            BridgeEvent::Wake { .. } | BridgeEvent::TimerFired { .. } | BridgeEvent::Notified { .. } | BridgeEvent::NotificationOpened { .. } => {}
            // `AppState::confirmations` keeps the cards.
            BridgeEvent::Confirmations { .. } => {}
            BridgeEvent::Transcript { id, transcript } => {
                // Written again (a better transcript): the same entry.
                if let Some(entry) = self.transcripts.iter_mut().rev().find(|e| e.id == *id) {
                    entry.transcript = transcript.clone();
                    return;
                }
                if self.transcripts.len() == TRANSCRIPTS {
                    self.transcripts.pop_front();
                }
                let at = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
                self.transcripts.push_back(TranscriptEntry { id: *id, at, transcript: transcript.clone(), reply: None, spoken: None });
            }
            BridgeEvent::Reply { id, text, actions, understood, by, .. } => {
                if let Some(entry) = self.transcripts.iter_mut().rev().find(|e| e.id == *id) {
                    entry.reply = Some(ReplyEntry { text: text.clone(), actions: actions.clone(), understood: *understood, by: by.clone() });
                }
            }
            BridgeEvent::Spoken { id, spoken } => {
                if let Some(entry) = self.transcripts.iter_mut().rev().find(|e| e.id == *id) {
                    entry.spoken = Some(spoken.clone());
                }
            }
            // `AppState::stt_error` keeps the last error.
            BridgeEvent::Listening { .. } | BridgeEvent::Hearing { .. } | BridgeEvent::Utterance { .. } | BridgeEvent::VoiceError { .. } => {}
            BridgeEvent::VoiceState { state } => self.voice = Some(state.clone()),
            BridgeEvent::Disconnected { reason, .. } => {
                self.kind = "offline";
                self.message = Some(reason.clone());
            }
        }
    }
}

/// Each board's [`Link`], and the host's.
#[derive(Default)]
struct Devices {
    /// By the session's target.
    boards: BTreeMap<String, Link>,
    /// The host's own events: no board found, alerts.
    host: Link,
    /// The target of the board picked in the UI's switcher, while it's there.
    shown: Option<String>,
    /// The names given to the boards, by id (`Settings::names`).
    names: BTreeMap<String, String>,
}

impl Devices {
    fn record(&mut self, event: &ManagerEvent) {
        let Some(target) = &event.target else {
            self.host.record(&event.event);
            return;
        };
        // The notch has its own window: not a board to switch to, flash or update.
        if target == yoru_core::notch::TARGET {
            return;
        }
        if let BridgeEvent::Disconnected { .. } = &event.event {
            self.boards.remove(target);
            // A UI that knows one board shows it gone once none is left.
            if self.boards.is_empty() {
                self.host.record(&event.event);
            }
            return;
        }
        let link = self.boards.entry(target.clone()).or_insert_with(|| Link { kind: "searching", ..Default::default() });
        link.target = Some(target.clone());
        link.id = event.board.clone().or(link.id.take());
        link.board_kind = event.board_kind.or(link.board_kind);
        link.record(&event.event);
    }

    /// The board named by its id or its session's target.
    fn find(&self, board: &str) -> Option<&Link> {
        self.boards.get(board).or_else(|| self.boards.values().find(|l| l.id.as_deref() == Some(board)))
    }

    /// The board the UI shows: the one picked, else the primary one, else
    /// the first connected. A board picked that is gone (unplugged, or being
    /// flashed) is waited for, not swapped for another.
    fn current(&self, primary: Option<&str>) -> Option<&Link> {
        if let Some(target) = &self.shown {
            return self.boards.get(target);
        }
        let connected = || self.boards.values().filter(|l| l.kind == "connected");
        primary
            .and_then(|p| connected().find(|l| l.id.as_deref() == Some(p)))
            .or_else(|| connected().min_by_key(|l| l.connected_at))
            .or_else(|| self.boards.values().next())
    }

    fn infos(&self, primary: Option<&str>) -> Vec<DeviceInfo> {
        let current = self.current(primary).and_then(|l| l.target.clone());
        self.boards
            .values()
            .map(|l| DeviceInfo {
                target: l.target.clone().unwrap_or_default(),
                id: l.id.clone(),
                name: l.id.as_ref().and_then(|id| self.names.get(id)).cloned(),
                kind: l.board_kind,
                link: l.kind,
                port: l.port.clone(),
                firmware: l.firmware.clone(),
                primary: primary.is_some() && l.id.as_deref() == primary,
                current: l.target == current,
            })
            .collect()
    }
}

/// One board, for the device switcher.
#[derive(Clone, Serialize)]
struct DeviceInfo {
    target: String,
    id: Option<String>,
    /// The name it was given, if any.
    name: Option<String>,
    kind: Option<BoardKind>,
    /// `searching` until its `hello`, then `connected`.
    link: &'static str,
    port: Option<String>,
    firmware: Option<BoardFirmware>,
    primary: bool,
    /// The board the UI shows and commands without `board` reach.
    current: bool,
}

struct AppState {
    devices: Mutex<Devices>,
    manager: Mutex<Option<BoardManager>>,
    settings: Mutex<Settings>,
    settings_path: Option<PathBuf>,
    /// The primary board's id, handed to every bridge.
    primary: Arc<Mutex<Option<String>>>,
    /// Shares the bridge's connection with MCP servers; `None` if it couldn't listen.
    hub: Option<Arc<Hub>>,
    hub_error: Option<String>,
    /// esptool holds the port (identify or flash in progress).
    device_busy: AtomicBool,
    /// Where esptool's Python and virtualenv live.
    esptool_dir: PathBuf,
    /// Handed to every bridge; `apply_voice` swaps what's in it.
    voice: Arc<Mutex<VoiceConfig>>,
    /// Handed to every bridge; kept in their own file.
    timers: Arc<Timers>,
    /// Handed to every bridge and to the assistant's hosts: the cards it waits on.
    confirmations: Arc<Confirmations>,
    /// Handed to every bridge.
    follow_pointer: Arc<AtomicBool>,
    /// Yoru the assistant: handed to every bridge.
    assistant: Arc<Assistant>,
    /// What it watches for the user, run by the scheduler.
    watchers: Arc<Watchers>,
    /// The connectors and the scheduler.
    services: assistant::Services,
    /// The tray menu's words, kept to rebuild it when "do not disturb" changes.
    tray_labels: Mutex<TrayLabels>,
    /// Speech-to-text: `off`, `starting`, `ready` or `error`, and why.
    stt_state: Arc<Mutex<(&'static str, Option<String>)>>,
    /// Text-to-speech, likewise.
    tts_state: Arc<Mutex<(&'static str, Option<String>)>>,
    /// The language model, likewise.
    llm_state: Arc<Mutex<(&'static str, Option<String>)>>,
    /// The text-to-speech engines being installed: the latest line of their output.
    installing: Mutex<BTreeMap<Engine, String>>,
    /// The model being downloaded and how far along (percent).
    download: Mutex<Option<(String, f32)>>,
    cancel_download: AtomicBool,
    /// EmbeddingGemma, when downloaded: the memory searches with it.
    embedder: Mutex<Option<Arc<IntentModel>>>,
    /// Voice prints of who speaks (`None` off a Mac).
    voiceprinter: Option<Arc<yoru_core::voiceprint::Voiceprinter>>,
}

impl AppState {
    /// The id of the board the UI shows, when it has one.
    fn current_id(&self) -> Option<String> {
        let primary = self.primary.lock().unwrap().clone();
        self.devices.lock().unwrap().current(primary.as_deref()).and_then(|l| l.id.clone())
    }

    /// The board a command reaches: `board` (an id, a kind, or a session's
    /// target), else the one the UI shows.
    fn board(&self, board: Option<String>) -> Board {
        let by_target = |b: &str| self.devices.lock().unwrap().boards.get(b).and_then(|l| l.id.clone());
        let board = board.map(|b| by_target(&b).unwrap_or(b));
        self::board().on(board.or_else(|| self.current_id()))
    }

    fn save_settings(&self) {
        let Some(path) = &self.settings_path else { return };
        if let Some(dir) = path.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let settings = self.settings.lock().unwrap().clone();
        if let Ok(json) = serde_json::to_string_pretty(&settings) {
            let _ = fs::write(path, json);
        }
    }
}

/// Make the bridge's voice config match the settings: start (or keep)
/// the whisper-server, Piper and llama-server sidecars, or stop them.
fn apply_voice(state: &AppState) {
    let settings = state.settings.lock().unwrap().voice.clone();
    let (current_stt, current_tts, current_agent, current_intent, current_turn) = {
        let voice = state.voice.lock().unwrap();
        (voice.stt.clone(), voice.tts.clone(), voice.agent.clone(), voice.intent.clone(), voice.turn.clone())
    };
    let stt = sidecar(
        settings.enabled.then(|| stt_config(&settings)),
        current_stt.filter(|s| settings.enabled && s.is_kept_warm() == settings.keep_warm && stt_config(&settings).is_ok_and(|c| s.config() == &c)),
        &state.stt_state,
        // A cloud model's limits are answered by a downloaded one.
        |config| warm(Stt::new(config).with_fallback(stt::local_fallback()).kept_warm(settings.keep_warm), Stt::rewarm),
        |stt: &Arc<Stt>| stt.warm_up().map_err(|e| e.to_string()),
    );
    let wanted_tts = (settings.enabled && settings.speak).then(|| tts_config(&settings));
    let keep_tts = current_tts.filter(|t| t.is_kept_warm() == settings.keep_warm && matches!(&wanted_tts, Some(Ok(c)) if t.config() == c));
    let tts = sidecar(
        wanted_tts,
        keep_tts,
        &state.tts_state,
        |config| warm(Tts::new(config).kept_warm(settings.keep_warm), Tts::rewarm),
        |tts: &Arc<Tts>| tts.warm_up().map_err(|e| e.to_string()),
    );
    let wanted_llm = (settings.enabled && settings.llm).then(|| llm_config(&settings));
    let keep_agent = current_agent.filter(|a| a.llm().is_kept_warm() == settings.keep_warm && matches!(&wanted_llm, Some(Ok(c)) if a.llm().config() == c));
    let agent = sidecar(
        wanted_llm,
        keep_agent,
        &state.llm_state,
        |config| Arc::new(Agent::new(warm(Llm::new(config).with_fallback(llm::local_fallback()).kept_warm(settings.keep_warm), Llm::rewarm))),
        |agent: &Arc<Agent>| agent.llm().warm_up().map_err(|e| e.to_string()),
    );
    let dump_dir = settings.keep_recordings.then(voice::default_dump_dir).flatten();
    let listens = settings.enabled;
    // EmbeddingGemma: the follow-ups' meaning, and the memory's search
    // whenever it is downloaded.
    let intent_wanted = listens && settings.board_follow_up;
    let embedder = installed_path(&settings.intent_model, Kind::Intent).and_then(|path| {
        let current = current_intent.or_else(|| state.embedder.lock().unwrap().clone());
        current.filter(|i| i.path() == path).or_else(|| {
            let model = Arc::new(IntentModel::new(path)?);
            if settings.keep_warm && intent_wanted {
                let m = model.clone();
                thread::spawn(move || drop(m.warm_up()));
            }
            Some(model)
        })
    });
    *state.embedder.lock().unwrap() = embedder.clone();
    state.assistant.memory.set_embedder(embedder.clone().map(|m| m as Arc<dyn yoru_core::assistant::memory::Embedder>));
    state.assistant.history.set_embedder(embedder.clone().map(|m| m as Arc<dyn yoru_core::assistant::memory::Embedder>));
    let intent = embedder.filter(|_| intent_wanted);
    let turn = installed_path(&settings.turn_model, Kind::Turn).filter(|_| listens).map(|path| {
        current_turn.filter(|t| t.path() == path).unwrap_or_else(|| {
            let model = Arc::new(SmartTurn::new(path));
            let m = model.clone();
            thread::spawn(move || drop(m.warm_up()));
            model
        })
    });
    cloud::live::choose(&settings.live_model);
    *state.voice.lock().unwrap() = VoiceConfig { dump_dir, stt, tts, agent, follow_up: settings.board_follow_up, intent, turn, voiceprint: state.voiceprinter.clone(), language: None, live: (!settings.live.is_empty()).then(|| settings.live.clone()) };
    apply_language(state);
}

/// Where the downloaded model `id` of `kind` is; `None` for none picked or not downloaded yet.
fn installed_path(id: &str, kind: Kind) -> Option<PathBuf> {
    Model::by_id(id).filter(|m| m.kind == kind && m.is_installed()).and_then(Model::path)
}

/// The app's language (`it`, `en`): the one picked, else the system's.
pub(crate) fn app_language(state: &AppState) -> String {
    state.settings.lock().unwrap().ui_language.clone().unwrap_or_else(|| yoru_core::intents::system_language().into())
}

/// Have Yoru answer in the app's language, whatever language it hears.
fn apply_language(state: &AppState) {
    let language = app_language(state);
    state.assistant.set_language(Some(&language));
    let mut voice = state.voice.lock().unwrap();
    // Only a voice that acts them out gets the audio tags taught.
    state.assistant.set_audio_tags(voice.tts.as_ref().is_some_and(|t| t.reads_audio_tags(&language)));
    if let Some(agent) = &voice.agent {
        agent.set_language(Some(&language));
    }
    voice.language = Some(language);
}

/// `sidecar` shared, with its servers started again whenever they stop
/// while it's [kept warm](Stt::kept_warm).
fn warm<T: Send + Sync + 'static, E: 'static>(sidecar: T, rewarm: fn(&T) -> Result<(), E>) -> Arc<T> {
    let sidecar = Arc::new(sidecar);
    keep_warm(&sidecar, move |s| drop(rewarm(s)));
    sidecar
}

/// One sidecar for [`apply_voice`]: off (`wanted` is `None`), not possible
/// (`Some(Err)`), the running one when `keep` has it, or a new one warmed up
/// in the background. `status` follows.
fn sidecar<C, T: Send + Sync + 'static>(
    wanted: Option<Result<C, String>>,
    keep: Option<Arc<T>>,
    status: &Arc<Mutex<(&'static str, Option<String>)>>,
    make: impl FnOnce(C) -> Arc<T>,
    warm_up: impl FnOnce(&Arc<T>) -> Result<(), String> + Send + 'static,
) -> Option<Arc<T>> {
    match wanted {
        None => {
            *status.lock().unwrap() = ("off", None);
            None
        }
        Some(Err(why)) => {
            *status.lock().unwrap() = ("error", Some(why));
            None
        }
        Some(Ok(_)) if keep.is_some() => keep,
        Some(Ok(config)) => {
            let sidecar = make(config);
            *status.lock().unwrap() = ("starting", None);
            let (warm, status) = (sidecar.clone(), status.clone());
            thread::spawn(move || {
                *status.lock().unwrap() = match warm_up(&warm) {
                    Ok(()) => ("ready", None),
                    Err(e) => ("error", Some(e)),
                }
            });
            Some(sidecar)
        }
    }
}

fn tts_config(settings: &VoiceSettings) -> Result<TtsConfig, String> {
    let voices: BTreeMap<String, String> = settings
        .voices
        .iter()
        .filter(|(_, id)| Model::by_id(id).is_some_and(|m| m.kind == Kind::Voice && m.is_installed()) || CloudRef::by_id(id).is_some_and(|r| r.model.kind == Kind::Voice))
        .map(|(l, id)| (l.clone(), id.to_string()))
        .collect();
    if voices.is_empty() {
        return Err("no voice downloaded yet".into());
    }
    let config = TtsConfig::new(tts::installed_engines(), voices)?;
    if let Some(e) = config.engines().find(|e| !config.pythons.contains_key(e)) {
        return Err(format!("{} isn't installed yet", e.name()));
    }
    Ok(config)
}

fn llm_config(settings: &VoiceSettings) -> Result<LlmConfig, String> {
    if cloud::is_cloud_id(&settings.llm_model) {
        return cloud::Client::new(&settings.llm_model, Kind::Llm).map(LlmConfig::Cloud);
    }
    let server = llm::find_server().ok_or("llama-server not found: reinstall the app, or install llama.cpp (brew install llama.cpp on macOS)")?;
    let model = Model::by_id(&settings.llm_model).filter(|m| m.kind == Kind::Llm).ok_or_else(|| format!("unknown language model {}", settings.llm_model))?;
    if !model.is_installed() {
        return Err(format!("the {} model isn't downloaded yet", model.id));
    }
    Ok(LlmConfig::Local(LocalLlm { server, model: model.path().ok_or("no data folder for the models")?, gpu_layers: None }))
}

fn stt_config(settings: &VoiceSettings) -> Result<SttConfig, String> {
    if cloud::is_cloud_id(&settings.model) {
        return Ok(SttConfig { engine: SttEngine::Cloud(cloud::Client::new(&settings.model, Kind::Whisper)?), language: settings.language });
    }
    if settings.model == stt::PARAKEET {
        return Ok(SttConfig { engine: stt::parakeet()?, language: settings.language });
    }
    let server = stt::find_server().ok_or("whisper-server not found: reinstall the app, or install whisper.cpp (brew install whisper-cpp on macOS)")?;
    let model = Model::by_id(&settings.model).ok_or_else(|| format!("unknown model {}", settings.model))?;
    if !model.is_installed() {
        return Err(format!("the {} model isn't downloaded yet", model.id));
    }
    Ok(SttConfig { engine: SttEngine::Local { server, model: model.path().ok_or("no data folder for the models")? }, language: settings.language })
}

#[derive(Serialize)]
struct ModelInfo {
    id: String,
    kind: Kind,
    language: Option<&'static str>,
    /// What speaks a voice.
    engine: Option<Engine>,
    bytes: u64,
    note: &'static str,
    license: &'static str,
    /// Downloaded; for a cloud model, its provider has a key.
    installed: bool,
    /// The [`cloud::Provider`] that runs it, for a cloud model.
    provider: Option<&'static str>,
}

#[derive(Serialize)]
struct ProviderInfo {
    id: &'static str,
    name: &'static str,
    note: &'static str,
    keys_url: &'static str,
    key_env: &'static str,
    /// Where its key comes from, if it has one.
    key: Option<KeySource>,
}

#[derive(Serialize)]
struct VoiceInfo {
    settings: VoiceSettings,
    /// The whisper-server binary, if found.
    server: Option<String>,
    models: Vec<ModelInfo>,
    stt: &'static str,
    stt_error: Option<String>,
    /// Piper's virtualenv interpreter, if installed.
    piper: Option<String>,
    /// While Piper installs: the latest line of its output.
    piper_install: Option<String>,
    tts: &'static str,
    tts_error: Option<String>,
    /// Why the downloaded voice is answering instead of the cloud one, while it is.
    tts_fallback: Option<String>,
    /// The llama-server binary, if found.
    llm_server: Option<String>,
    llm: &'static str,
    llm_error: Option<String>,
    download: Option<(String, f32)>,
    /// The online services that can run the models instead.
    providers: Vec<ProviderInfo>,
    hardware: Hardware,
    recommendation: Recommendation,
    /// Gemini Live's voices: the name and how Google describes it.
    live_voices: Vec<(&'static str, &'static str, &'static str)>,
    /// Gemini Live's models the user may pick, with a note.
    live_models: Vec<(&'static str, &'static str)>,
}

fn voice_info_of(state: &AppState) -> VoiceInfo {
    let (hardware, recommendation) = hardware();
    let (stt, stt_error) = state.stt_state.lock().unwrap().clone();
    let (tts, tts_error) = state.tts_state.lock().unwrap().clone();
    let (llm, llm_error) = state.llm_state.lock().unwrap().clone();
    let installing = state.installing.lock().unwrap().clone();
    VoiceInfo {
        settings: state.settings.lock().unwrap().voice.clone(),
        server: stt::find_server().map(|p| p.display().to_string()),
        models: models::MODELS
            .iter()
            .map(|m| ModelInfo { id: m.id.into(), kind: m.kind, language: m.language, engine: m.engine(), bytes: m.bytes(), note: m.note, license: m.license, installed: m.is_installed(), provider: None })
            .chain(parakeet_model())
            .chain(cloud_models())
            .collect(),
        stt,
        stt_error,
        piper: Engine::Piper.python().map(|p| p.display().to_string()),
        piper_install: installing.get(&Engine::Piper).cloned(),
        tts,
        tts_error,
        tts_fallback: state.voice.lock().unwrap().tts.as_ref().and_then(|t| t.cloud_trouble()),
        llm_server: llm::find_server().map(|p| p.display().to_string()),
        llm,
        llm_error,
        download: state.download.lock().unwrap().clone(),
        providers: cloud::PROVIDERS
            .iter()
            .map(|p| ProviderInfo { id: p.id, name: p.name, note: p.note, keys_url: p.keys_url, key_env: p.key_env, key: p.key_source().map(|(_, s)| s) })
            .collect(),
        hardware,
        recommendation,
        live_voices: cloud::live::VOICES.to_vec(),
        live_models: cloud::live::CHOICES.to_vec(),
    }
}

/// Parakeet among the local speech-to-text models, on a Mac: the meetings'
/// model, downloaded once for both.
fn parakeet_model() -> Option<ModelInfo> {
    cfg!(target_os = "macos").then(|| ModelInfo {
        id: stt::PARAKEET.into(),
        kind: Kind::Whisper,
        language: None,
        engine: None,
        bytes: stt::PARAKEET_BYTES,
        note: "NVIDIA's Parakeet on the Neural Engine: accurate in Italian, about 0.1 s a command, leaves the GPU to the language model",
        license: "CC-BY-4.0",
        installed: stt::parakeet_installed(),
        provider: None,
    })
}

/// The cloud models, after the local ones of each kind.
fn cloud_models() -> Vec<ModelInfo> {
    [Kind::Whisper, Kind::Llm, Kind::Voice]
        .into_iter()
        .flat_map(CloudRef::of_kind)
        .map(|r| {
            let installed = r.provider.api_key().is_some();
            ModelInfo { id: r.id(), kind: r.model.kind, language: r.model.language, engine: None, bytes: 0, note: r.model.note, license: "", installed, provider: Some(r.provider.id) }
        })
        .collect()
}

/// Save a provider's API key (`None` or empty forgets it), check it, and
/// start what was waiting for it.
#[tauri::command]
async fn set_api_key(app: AppHandle, provider: String, key: Option<String>) -> Result<VoiceInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let p = Provider::by_id(&provider).ok_or_else(|| format!("unknown provider {provider}"))?;
        cloud::set_api_key(p, key.as_deref()).map_err(|e| e.to_string())?;
        // The key is already stored even if the provider check fails.
        apply_voice(&state);
        // Something free of it: it only proves the key works.
        if key.as_deref().is_some_and(|k| !k.trim().is_empty()) {
            p.check_key().map_err(|e| e.to_string())?;
        }
        Ok(voice_info_of(&state))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Save where a service is (Bedrock's region, Foundry's resource or its
/// Target URI; `None` or empty forgets it), then check its key there when
/// it has one.
#[tauri::command]
async fn set_service_place(provider: String, place: Option<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let p = Provider::by_id(&provider).ok_or_else(|| format!("unknown provider {provider}"))?;
        cloud::set_place(p, place.as_deref()).map_err(|e| e.to_string())?;
        match p.check_key() {
            Ok(()) | Err(CloudError::NoKey { .. } | CloudError::RateLimited { .. }) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Whether a provider's key works: `valid`, `invalid` (refused or missing) or
/// `unknown` (it couldn't be asked), with why.
#[derive(Serialize)]
struct KeyCheck {
    state: &'static str,
    error: Option<String>,
}

#[tauri::command]
async fn check_api_key(provider: String) -> Result<KeyCheck, String> {
    let p = Provider::by_id(&provider).ok_or_else(|| format!("unknown provider {provider}"))?;
    tauri::async_runtime::spawn_blocking(move || match p.check_key() {
        // A limit reached still means the key was taken.
        Ok(()) | Err(CloudError::RateLimited { .. }) => KeyCheck { state: "valid", error: None },
        Err(e @ (CloudError::BadKey { .. } | CloudError::NoKey { .. })) => KeyCheck { state: "invalid", error: Some(e.to_string()) },
        Err(e) => KeyCheck { state: "unknown", error: Some(e.to_string()) },
    })
    .await
    .map_err(|e| e.to_string())
}

/// Open the page where a provider gives out API keys, in the browser.
#[tauri::command]
fn open_key_page(provider: String) -> Result<(), String> {
    let p = Provider::by_id(&provider).ok_or_else(|| format!("unknown provider {provider}"))?;
    open_in_browser(p.keys_url)
}

/// Only the app's own fixed addresses come here, never one from outside.
fn open_in_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(url).spawn().map(drop).map_err(|e| e.to_string())
}

/// The voices the ElevenLabs account can speak with: its own, then ElevenLabs'.
#[tauri::command]
async fn elevenlabs_voices() -> Result<Vec<AccountVoice>, String> {
    tauri::async_runtime::spawn_blocking(|| elevenlabs::voices().map_err(|e| e.to_string())).await.map_err(|e| e.to_string())?
}

/// What Yoru said with a cloud voice, every source, newest first ([`spoken`]).
#[tauri::command]
fn spoken_clips() -> Vec<spoken::Clip> {
    spoken::list()
}

/// The WAV of a spoken clip, as bytes rather than a JSON list of numbers.
#[tauri::command]
fn spoken_audio(id: String) -> Result<tauri::ipc::Response, String> {
    spoken::audio(&id).map(tauri::ipc::Response::new).map_err(|e| e.to_string())
}

#[tauri::command]
fn delete_spoken(id: String) -> Result<Vec<spoken::Clip>, String> {
    spoken::delete(&id).map_err(|e| e.to_string())?;
    Ok(spoken::list())
}

/// Forget every clip of `source` (`elevenlabs`, `gemini-live`).
#[tauri::command]
fn clear_spoken(source: String) -> Result<(), String> {
    spoken::clear(&source).map_err(|e| e.to_string())
}

/// Zip clips `ids` of `source` (all of its when empty) into Downloads and
/// show the zip in the file manager; returns its path.
#[tauri::command]
async fn export_spoken(source: String, ids: Vec<String>) -> Result<String, String> {
    let path = tauri::async_runtime::spawn_blocking(move || spoken::export(&source, &ids)).await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
    reveal(&path);
    Ok(path.display().to_string())
}

/// Select `path` in Finder (Explorer, or open its folder elsewhere).
fn reveal(path: &std::path::Path) {
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("open").arg("-R").arg(path).spawn();
    #[cfg(windows)]
    let r = std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let r = std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn();
    if let Err(e) = r {
        eprintln!("could not show {}: {e}", path.display());
    }
}

#[tauri::command]
fn voice_info(state: State<AppState>) -> VoiceInfo {
    voice_info_of(&state)
}

#[tauri::command]
fn set_voice(state: State<AppState>, settings: VoiceSettings) -> VoiceInfo {
    state.settings.lock().unwrap().voice = settings;
    state.save_settings();
    apply_voice(&state);
    voice_info_of(&state)
}

#[tauri::command]
async fn download_model(app: AppHandle, id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let model = if id == stt::PARAKEET { None } else { Some(Model::by_id(&id).ok_or_else(|| format!("unknown model {id}"))?) };
        {
            let mut download = state.download.lock().unwrap();
            if download.is_some() {
                return Err("another model is downloading".to_string());
            }
            *download = Some((id.clone(), 0.0));
        }
        state.cancel_download.store(false, Ordering::SeqCst);
        let progress = |percent: f32| *state.download.lock().unwrap() = Some((id.clone(), percent));
        let result = match model {
            Some(model) => model.download(&state.cancel_download, |p| progress(p.unwrap_or(0.0))).map(|_| ()).map_err(|e| e.to_string()),
            // FluidAudio fetches it, as for the meetings (no cancel).
            None => yoru_core::meetings::download_model(|f| progress((f * 100.0).floor() as f32)).map_err(|e| e.to_string()),
        };
        *state.download.lock().unwrap() = None;
        result?;
        // The model voice was waiting for.
        apply_voice(&state);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cancel_download(state: State<AppState>) {
    state.cancel_download.store(true, Ordering::SeqCst);
}

#[tauri::command]
fn delete_model(state: State<AppState>, id: String) -> Result<VoiceInfo, String> {
    let model = Model::by_id(&id).ok_or_else(|| format!("unknown model {id}"))?;
    {
        // Stop the server that has it open first.
        let mut voice = state.voice.lock().unwrap();
        if voice.stt.as_ref().is_some_and(|s| s.config().engine.model_path() == model.path().as_deref()) {
            voice.stt = None;
        }
        if voice.tts.as_ref().is_some_and(|t| t.config().voices.values().any(|v| v == model.id)) {
            voice.tts = None;
        }
        if let Some(agent) = voice.agent.take_if(|a| a.llm().config().model_path() == model.path().as_deref()) {
            agent.llm().shutdown();
        }
    }
    model.remove().map_err(|e| e.to_string())?;
    apply_voice(&state);
    Ok(voice_info_of(&state))
}

/// Set a text-to-speech engine up: a virtualenv made with esptool's Python
/// (downloaded first if the machine has none), then `pip install` it.
#[tauri::command]
async fn install_engine(app: AppHandle, engine: Engine) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        {
            let mut installing = state.installing.lock().unwrap();
            if installing.contains_key(&engine) {
                return Err(format!("{} is already being installed", engine.name()));
            }
            installing.insert(engine, "Getting Python".into());
        }
        let progress = |line: String| {
            state.installing.lock().unwrap().insert(engine, line);
        };
        let on_event = |e| {
            if let FlashEvent::Setup { message, percent } = e {
                progress(percent.map_or(message.clone(), |p| format!("{message} {p:.0}%")));
            }
        };
        let result = setup::python(&state.esptool_dir, on_event).and_then(|python| tts::install(engine, &python, progress));
        state.installing.lock().unwrap().remove(&engine);
        result.map_err(|e| e.to_string())?;
        apply_voice(&state);
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn board() -> Board {
    Board::new(None, &format!("yoru-app/{}", env!("CARGO_PKG_VERSION")))
}

/// The board's own voice settings (it keeps them in NVS); `None` where it
/// doesn't say.
#[derive(serde::Serialize)]
struct BoardVoice {
    volume: Option<u8>,
    wake_sound: Option<bool>,
    /// The wake word it listens for (an id of `wake_words`).
    wake_word: Option<String>,
    wake_words: Vec<String>,
}

#[tauri::command]
async fn board_voice(state: State<'_, AppState>, board: Option<String>) -> Result<BoardVoice, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let state = board.call_tool("get_state", serde_json::json!({})).map_err(|e| e.to_string())?;
        let s = state.structured_content.unwrap_or_default();
        Ok(BoardVoice {
            volume: s.pointer("/audio/volume").and_then(|v| v.as_u64()).map(|v| v as u8),
            wake_sound: s.pointer("/voice/wake_sound").and_then(|v| v.as_bool()),
            wake_word: s.pointer("/voice/wake_word_id").and_then(|v| v.as_str()).map(str::to_string),
            wake_words: s
                .pointer("/voice/wake_words")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|w| w.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

fn call_board(board: &Board, name: &'static str, args: serde_json::Value) -> Result<(), String> {
    let result = board.call_tool(name, args).map_err(|e| e.to_string())?;
    if result.is_error { Err(result.text()) } else { Ok(()) }
}

/// Call tool `name` on `board` (an id or a kind), or on the board the UI shows.
async fn call_board_on(state: State<'_, AppState>, board: Option<String>, name: &'static str, args: serde_json::Value) -> Result<(), String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || call_board(&board, name, args)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn set_board_volume(state: State<'_, AppState>, board: Option<String>, percent: u8) -> Result<(), String> {
    call_board_on(state, board, "set_volume", serde_json::json!({"percent": percent})).await
}

/// A chime when the board hears the wake word.
#[tauri::command]
async fn set_board_wake_sound(state: State<'_, AppState>, board: Option<String>, on: bool) -> Result<(), String> {
    call_board_on(state, board, "set_mic", serde_json::json!({"wake_sound": on})).await
}

/// The word the board wakes on: one of `BoardVoice::wake_words`.
#[tauri::command]
async fn set_board_wake_word(state: State<'_, AppState>, board: Option<String>, word: String) -> Result<(), String> {
    call_board_on(state, board, "set_wake_word", serde_json::json!({"word": word})).await
}

/// One of the board's own sounds, now.
#[tauri::command]
async fn play_board_sound(state: State<'_, AppState>, board: Option<String>, name: String) -> Result<(), String> {
    call_board_on(state, board, "play_sound", serde_json::json!({"name": name})).await
}

/// A Yoru's settings, as its `get_settings` gives them: each as
/// `{"value","min","max"}` under its name, plus `wake_word`.
#[tauri::command]
async fn yoru_settings(state: State<'_, AppState>, board: Option<String>) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let result = board.call_tool("get_settings", serde_json::json!({})).map_err(|e| e.to_string())?;
        if result.is_error {
            return Err(result.text());
        }
        result.structured_content.ok_or_else(|| "the board sent no settings".to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Change one of a Yoru's settings, within its range (switches are 0 or 1).
#[tauri::command]
async fn yoru_set_setting(state: State<'_, AppState>, board: Option<String>, name: String, value: i64) -> Result<(), String> {
    call_board_on(state, board, "set_setting", serde_json::json!({"name": name, "value": value})).await
}

/// One of a Yoru's reactions, now.
#[tauri::command]
async fn yoru_react(state: State<'_, AppState>, board: Option<String>, name: String) -> Result<(), String> {
    call_board_on(state, board, "react", serde_json::json!({"name": name})).await
}

/// What a Yoru's animation clips need from it: `debug/...` test hooks, raw
/// JSON-RPC rather than MCP tools (Yoru's `docs/protocol.md`).
const CLIP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Send `method` to `board` and hand back its result.
async fn board_rpc(state: State<'_, AppState>, board: Option<String>, method: &'static str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        board.session(|call| call(method, params, CLIP_TIMEOUT)).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Every animation clip a Yoru has: `{name, seconds, loop}` each.
#[tauri::command]
async fn yoru_clips(state: State<'_, AppState>, board: Option<String>) -> Result<serde_json::Value, String> {
    let reply = board_rpc(state, board, "debug/clips", serde_json::json!({})).await?;
    reply.get("clips").cloned().ok_or_else(|| "the board sent no clips".to_string())
}

/// Play one of a Yoru's clips now, mirrored if asked, in the colours of
/// `source` (a service name) if given.
#[tauri::command]
async fn yoru_play_clip(state: State<'_, AppState>, board: Option<String>, name: String, mirror: bool, source: Option<String>) -> Result<(), String> {
    let mut params = serde_json::json!({"name": name, "mirror": mirror});
    if let Some(source) = source {
        params["source"] = source.into();
    }
    board_rpc(state, board, "debug/clip", params).await.map(drop)
}

/// Stop the clip a Yoru plays: looping ones never end on their own.
#[tauri::command]
async fn yoru_stop_clip(state: State<'_, AppState>, board: Option<String>) -> Result<(), String> {
    board_rpc(state, board, "debug/clip", serde_json::json!({"stop": true})).await.map(drop)
}

/// Open a Yoru's settings menu, on `page` if given, or close it.
#[tauri::command]
async fn yoru_show_menu(state: State<'_, AppState>, board: Option<String>, open: bool, page: Option<String>) -> Result<(), String> {
    let mut args = serde_json::json!({"open": open});
    if let Some(page) = page {
        args["page"] = page.into();
    }
    call_board_on(state, board, "show_menu", args).await
}

/// Say a test sentence through the board, with the voice of `language`.
#[tauri::command]
async fn test_voice(state: State<'_, AppState>, board: Option<String>, language: String) -> Result<(), String> {
    let text = if language == "it" { "Ciao! Questa è la mia voce." } else { "Hello! This is my voice." };
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || board.say(text, Some(&language)).map(drop).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[derive(Serialize)]
struct Status {
    /// The board this is about: its id and kind, once its `hello` said.
    board: Option<String>,
    board_kind: Option<BoardKind>,
    /// Every board, for the switcher, and the primary one's id.
    boards: Vec<DeviceInfo>,
    primary: Option<String>,
    link: &'static str,
    port: Option<String>,
    message: Option<String>,
    last: Option<Snapshot>,
    sent: Option<Snapshot>,
    sent_age_ms: Option<u64>,
    connected_age_ms: Option<u64>,
    firmware: Option<BoardFirmware>,
    logs: Vec<String>,
    voice: Option<String>,
    transcripts: Vec<TranscriptEntry>,
    port_setting: Option<String>,
    follow_pointer: bool,
    /// The board keeps listening after an answer.
    board_follow_up: bool,
    /// Yoru in the notch is on.
    notch: bool,
}

/// What the UI shows about `board` (an id or a target), or about the board it shows.
#[tauri::command]
fn status(state: State<AppState>, board: Option<String>) -> Status {
    let primary = state.primary.lock().unwrap().clone();
    // Read before the struct: a guard in a field lives to its end.
    let (port_setting, notch, board_follow_up) = {
        let settings = state.settings.lock().unwrap();
        (settings.port.clone(), settings.notch, settings.voice.board_follow_up)
    };
    let devices = state.devices.lock().unwrap();
    let link = board.as_deref().and_then(|b| devices.find(b)).or_else(|| devices.current(primary.as_deref())).unwrap_or(&devices.host);
    let age = |t: Option<Instant>| t.map(|t| t.elapsed().as_millis() as u64);
    Status {
        board: link.id.clone(),
        board_kind: link.board_kind,
        boards: devices.infos(primary.as_deref()),
        primary: primary.clone(),
        link: link.kind,
        port: link.port.clone(),
        message: link.message.clone(),
        last: link.last.clone(),
        sent: link.sent.clone(),
        sent_age_ms: age(link.sent_at),
        connected_age_ms: age(link.connected_at),
        firmware: link.firmware.clone(),
        logs: link.logs.iter().cloned().collect(),
        voice: link.voice.clone(),
        transcripts: link.transcripts.iter().cloned().collect(),
        port_setting,
        follow_pointer: state.follow_pointer.load(Ordering::Relaxed),
        board_follow_up,
        notch,
    }
}

#[tauri::command]
fn list_ports() -> Vec<PortInfo> {
    serial::list_ports()
}

#[tauri::command]
async fn set_port(app: AppHandle, port: Option<String>) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        state.settings.lock().unwrap().port = port.clone();
        state.save_settings();
        if state.device_busy.load(Ordering::SeqCst) {
            // The bridge comes back with the new setting once esptool is done.
            return;
        }
        restart_bridge(&app, port);
    })
    .await
    .map_err(|e| e.to_string())
}

/// Stop the bridge and start it again, with `port`.
fn restart_bridge(app: &AppHandle, port: Option<String>) {
    let state = app.state::<AppState>();
    // Dropping the old manager joins its threads and releases the ports.
    let old = state.manager.lock().unwrap().take();
    drop(old);
    *state.devices.lock().unwrap() = Devices { host: Link { kind: "searching", ..Default::default() }, ..Default::default() };
    let manager = start_bridge(app, port);
    *state.manager.lock().unwrap() = Some(manager);
}

/// USB, WiFi or both (`auto`): the bridge starts again the new way.
#[tauri::command]
async fn set_transport(app: AppHandle, transport: Transport) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let port = {
            let mut settings = state.settings.lock().unwrap();
            settings.transport = transport;
            settings.port.clone()
        };
        state.save_settings();
        if !state.device_busy.load(Ordering::SeqCst) {
            restart_bridge(&app, port);
        }
    })
    .await
    .map_err(|e| e.to_string())
}

/// A board this computer can reach on WiFi, without its key.
#[derive(Serialize)]
struct PairedBoard {
    id: String,
    kind: yoru_core::BoardKind,
    ssid: Option<String>,
}

#[derive(Serialize)]
struct WifiInfo {
    transport: Transport,
    paired: Vec<PairedBoard>,
    /// What the board says about its WiFi (`wifi/status`); `None` when it
    /// doesn't answer, or its firmware predates WiFi (1.4.3), with `error`.
    board: Option<serde_json::Value>,
    error: Option<String>,
}

/// One `wifi/...` request to the board: through the bridge, or over USB.
fn wifi_call(board: &Board, method: &str, params: serde_json::Value, timeout: std::time::Duration) -> Result<serde_json::Value, String> {
    board.session(|call| call(method, params.clone(), timeout)).map_err(|e| match e {
        yoru_core::CallError::Rpc { code: -32001, .. } => "plug the board in with the USB cable to change its WiFi".to_string(),
        yoru_core::CallError::Rpc { code: -32601, .. } => "the board's firmware has no WiFi: update it to 1.4.3 or newer".to_string(),
        other => other.to_string(),
    })
}

const WIFI_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[tauri::command]
async fn wifi_info(app: AppHandle, board: Option<String>) -> Result<WifiInfo, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let transport = state.settings.lock().unwrap().transport;
        let paired = wifi::load_paired().into_iter().map(|b| PairedBoard { id: b.id, kind: b.kind, ssid: b.ssid }).collect();
        let (board, error) = match wifi_call(&state.board(board), "wifi/status", serde_json::json!({}), WIFI_TIMEOUT) {
            Ok(status) => (Some(status), None),
            Err(e) => (None, Some(e)),
        };
        WifiInfo { transport, paired, board, error }
    })
    .await
    .map_err(|e| e.to_string())
}

/// The networks the board sees, strongest first.
#[tauri::command]
async fn wifi_scan(state: State<'_, AppState>, board: Option<String>) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || wifi_call(&board, "wifi/scan", serde_json::json!({}), yoru_core::hub::SCAN_TIMEOUT))
        .await
        .map_err(|e| e.to_string())?
}

/// Keep the pairing key a `wifi/set` or `wifi/pair` answer carries, with the
/// board's kind: it picks the service and the handshake used on WiFi.
fn keep_key(board: &Board, reply: &serde_json::Value, ssid: Option<&str>) -> Result<(), String> {
    let (Some(id), Some(key)) = (reply["id"].as_str(), reply["key"].as_str()) else { return Ok(()) };
    let kind = board.kind().map_err(|e| format!("couldn't tell which board this is: {e}"))?;
    wifi::remember(id, key, ssid.or(reply["ssid"].as_str()), kind).map_err(|e| format!("couldn't keep the pairing key: {e}"))
}

/// Put the board on network `ssid` (over USB) and pair this computer with it.
#[tauri::command]
async fn wifi_setup(state: State<'_, AppState>, board: Option<String>, ssid: String, password: String) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let reply = wifi_call(&board, "wifi/set", serde_json::json!({"ssid": ssid, "password": password}), WIFI_TIMEOUT)?;
        keep_key(&board, &reply, Some(&ssid))?;
        Ok(reply)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Turn the board's WiFi on or off, keeping its network.
#[tauri::command]
async fn wifi_enable(state: State<'_, AppState>, board: Option<String>, on: bool) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let reply = wifi_call(&board, "wifi/set", serde_json::json!({"enabled": on}), WIFI_TIMEOUT)?;
        keep_key(&board, &reply, None)?;
        Ok(reply)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Make the board forget its network and its key: no computer reaches it on WiFi any more.
#[tauri::command]
async fn wifi_forget(state: State<'_, AppState>, board: Option<String>) -> Result<serde_json::Value, String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let reply = wifi_call(&board, "wifi/forget", serde_json::json!({}), WIFI_TIMEOUT)?;
        if let Some(id) = reply["id"].as_str() {
            wifi::forget(id).map_err(|e| e.to_string())?;
        }
        Ok(reply)
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Pair this computer with a board whose WiFi is set up already (by another computer).
#[tauri::command]
async fn wifi_pair(state: State<'_, AppState>, board: Option<String>) -> Result<(), String> {
    let board = state.board(board);
    tauri::async_runtime::spawn_blocking(move || {
        let reply = wifi_call(&board, "wifi/pair", serde_json::json!({}), WIFI_TIMEOUT)?;
        let status = wifi_call(&board, "wifi/status", serde_json::json!({}), WIFI_TIMEOUT).unwrap_or_default();
        keep_key(&board, &reply, status["ssid"].as_str())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The boards found, for the device switcher.
#[tauri::command]
fn boards(state: State<AppState>) -> Vec<DeviceInfo> {
    let primary = state.primary.lock().unwrap().clone();
    state.devices.lock().unwrap().infos(primary.as_deref())
}

/// Tell the window the boards changed, and hand them back.
fn boards_changed(app: &AppHandle, state: State<AppState>) -> Vec<DeviceInfo> {
    let infos = boards(state);
    let _ = app.emit("boards", &infos);
    infos
}

/// Show `board` (a target or an id) in the UI: the `bridge` events and the
/// commands without `board` follow it. `None` goes back to the primary one.
#[tauri::command]
fn show_board(app: AppHandle, state: State<AppState>, board: Option<String>) -> Vec<DeviceInfo> {
    {
        let mut devices = state.devices.lock().unwrap();
        let target = board.and_then(|b| devices.find(&b).and_then(|l| l.target.clone()));
        devices.shown = target;
    }
    boards_changed(&app, state)
}

/// Make `board` (an id) the primary one: it says timers and alerts, and hub
/// clients reach it when several could. `None` leaves it to the order they
/// connected in.
#[tauri::command]
fn set_primary(app: AppHandle, state: State<AppState>, board: Option<String>) -> Vec<DeviceInfo> {
    *state.primary.lock().unwrap() = board.clone();
    state.settings.lock().unwrap().primary = board;
    state.save_settings();
    boards_changed(&app, state)
}

/// Give board `id` a name, so two Yorus can be told apart; an empty one
/// takes it away.
#[tauri::command]
fn rename_board(app: AppHandle, state: State<AppState>, id: String, name: String) -> Vec<DeviceInfo> {
    let name: String = name.trim().chars().take(24).collect();
    let names = {
        let mut settings = state.settings.lock().unwrap();
        if name.is_empty() {
            settings.names.remove(&id);
        } else {
            settings.names.insert(id, name);
        }
        settings.names.clone()
    };
    state.devices.lock().unwrap().names = names;
    state.save_settings();
    boards_changed(&app, state)
}

/// Yoru's eyes look at the mouse pointer, or about on their own.
#[tauri::command]
fn set_follow_pointer(state: State<AppState>, on: bool) {
    state.follow_pointer.store(on, Ordering::Relaxed);
    state.settings.lock().unwrap().ignore_pointer = !on;
    state.save_settings();
}

/// The board keeps listening after an answer, or not (the notch never does).
#[tauri::command]
fn set_board_follow_up(state: State<AppState>, on: bool) {
    state.settings.lock().unwrap().voice.board_follow_up = on;
    state.save_settings();
    apply_voice(&state);
}

/// Bring the app's window up (from the notch), on a meeting's tab when
/// one is given.
#[tauri::command]
fn show_app(app: AppHandle, meeting: Option<String>) {
    show_main(&app);
    if let Some(id) = meeting {
        let _ = app.emit_to("main", "open-meeting", id);
    }
}

/// Yoru in the Mac's notch, or not.
#[tauri::command]
fn set_notch(app: AppHandle, state: State<AppState>, on: bool) {
    state.settings.lock().unwrap().notch = on;
    state.save_settings();
    notch::apply(&app, on);
}

/// Whether Yoru opens at login.
#[tauri::command]
fn open_at_login() -> bool {
    login::enabled()
}

/// Open Yoru at login, or not.
#[tauri::command]
fn set_open_at_login(state: State<AppState>, on: bool) -> Result<bool, String> {
    login::set(on)?;
    state.settings.lock().unwrap().login_item_set = true;
    state.save_settings();
    Ok(login::enabled())
}

/// The first start of the installed app adds it to the login items, so the
/// meeting detection and the timers run after a restart without anyone
/// opening it. A copy run from elsewhere (a build) is left out.
fn first_login_item(state: &AppState) {
    if state.settings.lock().unwrap().login_item_set {
        return;
    }
    let installed = std::env::current_exe().is_ok_and(|p| p.starts_with("/Applications"));
    if !installed {
        return;
    }
    match login::set(true) {
        Ok(()) => {
            state.settings.lock().unwrap().login_item_set = true;
            state.save_settings();
            yoru_core::hostlog::line("login", "Yoru opens at login");
        }
        Err(e) => yoru_core::hostlog::line("login", &format!("adding the login item: {e}")),
    }
}

/// Whether this Mac syncs through iCloud, and how it's going.
#[tauri::command]
fn icloud_status(state: State<AppState>) -> serde_json::Value {
    let (on, audio) = {
        let s = state.settings.lock().unwrap();
        (s.icloud, !s.icloud_text_only)
    };
    #[cfg(target_os = "macos")]
    let status = serde_json::to_value(icloud::status()).unwrap_or_default();
    #[cfg(not(target_os = "macos"))]
    let status = serde_json::json!({});
    serde_json::json!({ "on": on, "audio": audio, "status": status })
}

/// Turn iCloud sync on or off on this Mac.
#[tauri::command]
fn set_icloud(app: AppHandle, state: State<AppState>, on: bool) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        if on && !icloud::entitled() {
            return Err("this build of Yoru can't use iCloud".into());
        }
        icloud::set_paused(!on);
        if on {
            icloud::start(&app);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &app;
    state.settings.lock().unwrap().icloud = on;
    state.save_settings();
    Ok(())
}

/// Whether meetings go to iCloud with their audio.
#[tauri::command]
fn set_icloud_audio(state: State<AppState>, on: bool) {
    yoru_core::assistant::synced::MEETING_AUDIO.store(on, Ordering::Relaxed);
    state.settings.lock().unwrap().icloud_text_only = !on;
    state.save_settings();
}

/// The app's language: `None` follows the system's.
#[tauri::command]
fn ui_language(state: State<AppState>) -> Option<String> {
    state.settings.lock().unwrap().ui_language.clone()
}

/// The tray menu's items, in the app's language.
#[derive(Clone, Deserialize)]
struct TrayLabels {
    show: String,
    /// "Do not disturb for 1 hour", and what ends it.
    quiet: String,
    resume: String,
    quit: String,
    /// The tooltip's "{n} unread".
    unread: String,
}

impl Default for TrayLabels {
    /// English until the window loads and sends the app's language.
    fn default() -> Self {
        Self {
            show: "Show Yoru".into(),
            quiet: "Do not disturb for 1 hour".into(),
            resume: "Turn off do not disturb".into(),
            quit: "Quit".into(),
            unread: "{n} unread".into(),
        }
    }
}

/// Keep the app's language and put the tray menu in it.
#[tauri::command]
fn set_ui_language(app: AppHandle, state: State<AppState>, language: Option<String>, tray: TrayLabels) -> Result<(), String> {
    let changed = {
        let mut settings = state.settings.lock().unwrap();
        let changed = settings.ui_language != language;
        settings.ui_language = language;
        changed
    };
    if changed {
        state.save_settings();
        apply_language(&state);
    }
    *state.tray_labels.lock().unwrap() = tray;
    update_tray(&app);
    Ok(())
}

/// Where the first-run setup and the tour stand.
#[derive(Serialize)]
struct Onboarding {
    done: bool,
    tour_version: u32,
}

#[tauri::command]
fn onboarding(state: State<AppState>) -> Onboarding {
    let settings = state.settings.lock().unwrap();
    Onboarding { done: settings.onboarding_done, tour_version: settings.tour_version }
}

/// Mark the setup done (or to do again), and the tour's version seen.
#[tauri::command]
fn set_onboarding(state: State<AppState>, done: Option<bool>, tour_version: Option<u32>) {
    {
        let mut settings = state.settings.lock().unwrap();
        if let Some(done) = done {
            settings.onboarding_done = done;
        }
        if let Some(v) = tour_version {
            settings.tour_version = v;
        }
    }
    state.save_settings();
}

/// Where the pointer is, as the board gets it: the mirror's eyes look there too.
#[tauri::command]
fn pointer_gaze() -> Option<(f32, f32)> {
    pointer::gaze()
}

/// One bundled firmware image.
#[derive(Serialize)]
struct Bundled {
    kind: BoardKind,
    size: usize,
    /// Its app descriptor: the version is what a board of `kind` gets when
    /// flashed. `None` when it isn't that board's firmware ([`firmware::check_image`]).
    image: Option<ImageInfo>,
}

#[derive(Serialize)]
struct FirmwareInfo {
    /// One per kind of board.
    bundled: Vec<Bundled>,
    /// `None` until esptool has been set up (done on first identify/flash).
    esptool: Option<Esptool>,
}

#[tauri::command]
async fn firmware_info(app: AppHandle) -> Result<FirmwareInfo, String> {
    let dir = app.state::<AppState>().esptool_dir.clone();
    let esptool = tauri::async_runtime::spawn_blocking(move || Esptool::installed(&dir)).await.map_err(|e| e.to_string())?;
    let bundled = BoardKind::ALL
        .into_iter()
        .map(|kind| Bundled { kind, size: firmware_for(kind).len(), image: firmware::check_image(kind, firmware_for(kind)).ok() })
        .collect();
    Ok(FirmwareInfo { bundled, esptool })
}

#[tauri::command]
async fn identify_board(app: AppHandle, port: Option<String>) -> Result<ChipInfo, String> {
    with_device(app, port, |app, tool, port| tool.chip_info(port, |e| emit_flash(app, e))).await
}

/// Flash `kind`'s firmware. Refused when the connected board says it is
/// another kind, or when the bundled image isn't that kind's: either would
/// leave the board with another board's display and pins.
#[tauri::command]
async fn flash_board(app: AppHandle, port: Option<String>, kind: Option<BoardKind>) -> Result<(), String> {
    let kind = kind.unwrap_or_default();
    let image = firmware_for(kind);
    let info = firmware::check_image(kind, image)?;
    // The board shown is on WiFi: it's updated over its link. esptool needs
    // USB, and must not take another board found there instead.
    if port.is_none() && let Some(id) = shown_wifi_board(&app.state::<AppState>()) {
        return update_over_link(app, id, image, info.version).await;
    }
    {
        let state = app.state::<AppState>();
        let target = port.clone().or_else(|| state.settings.lock().unwrap().port.clone()).or_else(|| current_usb_port(&state));
        let devices = state.devices.lock().unwrap();
        if let Some(link) = target.as_deref().and_then(|t| devices.boards.get(t))
            && link.kind == "connected"
            && let Some(running) = link.firmware.as_ref().and_then(BoardFirmware::kind)
            && running != kind
        {
            return Err(format!("this board is a {running}: refusing to flash {kind} firmware on it"));
        }
    }
    with_device(app, port, move |app, tool, port| {
        let path = std::env::temp_dir().join(format!("yoru-firmware-{}.bin", kind.profile().slug));
        fs::write(&path, image)?;
        let result = tool.flash(port, &path, |e| emit_flash(app, e));
        let _ = fs::remove_file(&path);
        result
    })
    .await
}

#[derive(Serialize)]
struct McpInfo {
    /// What MCP clients run: this executable with `args`.
    command: Option<String>,
    args: Vec<&'static str>,
    hub: Option<HubStatus>,
    hub_error: Option<String>,
    /// Claude Code has it among its MCP servers.
    registered: bool,
    config_path: Option<PathBuf>,
}

fn mcp_info_of(state: &AppState) -> McpInfo {
    let config = mcpconfig::status();
    McpInfo {
        command: std::env::current_exe().ok().map(|p| p.to_string_lossy().into_owned()),
        args: vec![mcp::FLAG],
        hub: state.hub.as_ref().map(|h| h.status()),
        hub_error: state.hub_error.clone(),
        registered: config.registered,
        config_path: config.config_path,
    }
}

#[tauri::command]
fn mcp_info(state: State<AppState>) -> McpInfo {
    mcp_info_of(&state)
}

/// Add this app to Claude Code's MCP servers, or take it out.
#[tauri::command]
fn claude_mcp(state: State<AppState>, connect: bool) -> Result<McpInfo, String> {
    if connect {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        mcpconfig::connect(&exe).map_err(|e| e.to_string())?;
    } else {
        mcpconfig::disconnect().map_err(|e| e.to_string())?;
    }
    Ok(mcp_info_of(&state))
}

/// The cards the assistant waits on.
#[tauri::command]
fn confirmations(state: State<AppState>) -> Vec<Confirmation> {
    state.confirmations.view()
}

/// Answer card `id`; false when it's no longer waiting.
#[tauri::command]
fn confirm(state: State<AppState>, id: String, allow: bool) -> bool {
    state.confirmations.answer(&id, allow)
}

/// The Timers tab: what's running.
#[derive(Serialize)]
struct TimersInfo {
    timers: Vec<TimerInfo>,
    pomodoro: Option<Pomodoro>,
    /// The bridge says what a timer was for when it's up.
    can_speak: bool,
}

fn timers_info_of(state: &AppState) -> TimersInfo {
    let t = &state.timers;
    TimersInfo { timers: t.list(), pomodoro: t.pomodoro(), can_speak: state.voice.lock().unwrap().tts.is_some() }
}

#[tauri::command]
fn timers_info(state: State<AppState>) -> TimersInfo {
    timers_info_of(&state)
}

/// Run one of `Timers::tools` (`set_timer`, `control_timer`, `update_timer`...), in the app's language.
#[tauri::command]
fn timer_tool(state: State<AppState>, name: String, arguments: serde_json::Value) -> Result<TimersInfo, String> {
    let language = app_language(&state);
    state.timers.call_tool(&name, &arguments, &language).ok_or_else(|| format!("unknown timer tool {name}"))??;
    Ok(timers_info_of(&state))
}

/// Silence whatever rings.
#[tauri::command]
fn dismiss_timers(state: State<AppState>) -> TimersInfo {
    state.timers.dismiss();
    timers_info_of(&state)
}

/// The serial port of the board the UI shows, when it's on USB.
/// The id of the board the window shows, when it's reached over WiFi.
fn shown_wifi_board(state: &AppState) -> Option<String> {
    let primary = state.primary.lock().unwrap().clone();
    let devices = state.devices.lock().unwrap();
    let link = devices.current(primary.as_deref())?;
    wifi::target(link.target.as_deref()?).is_some().then(|| link.id.clone()).flatten()
}

/// Update board `id` over its link (`ota/...`, see `yoru_core::ota`), with
/// the app's part of the merged `image`; progress goes out as `flash` events,
/// as esptool's does.
async fn update_over_link(app: AppHandle, id: String, image: &'static [u8], version: String) -> Result<(), String> {
    let app_part = ota::app_image(image).ok_or("the firmware image has no app to send")?;
    let board = app.state::<AppState>().board(Some(id));
    tauri::async_runtime::spawn_blocking(move || {
        board
            .session(|call| Ok(ota::update(call, app_part, &version, |p| {
                let percent = match p {
                    ota::Progress::Sent(f) => f * 100.0,
                    ota::Progress::Restarting => 100.0,
                };
                emit_flash(&app, FlashEvent::Progress { percent });
            })))
            .map_err(|e| e.to_string())?
    })
    .await
    .map_err(|e| e.to_string())?
}

fn current_usb_port(state: &AppState) -> Option<String> {
    let primary = state.primary.lock().unwrap().clone();
    let target = state.devices.lock().unwrap().current(primary.as_deref())?.target.clone()?;
    wifi::target(&target).is_none().then_some(target)
}

fn resume(state: &AppState, port: &str) {
    if let Some(manager) = state.manager.lock().unwrap().as_ref() {
        manager.resume(port);
    }
}

fn emit_flash(app: &AppHandle, event: FlashEvent) {
    let _ = app.emit("flash", &event);
}

/// Set esptool up if needed, stop the bridge, hand the port to esptool, then
/// start the bridge again.
async fn with_device<T: Send + 'static>(
    app: AppHandle,
    port: Option<String>,
    job: impl FnOnce(&AppHandle, &Esptool, &str) -> std::io::Result<T> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        if state.device_busy.swap(true, Ordering::SeqCst) {
            return Err("esptool is already talking to the board".to_string());
        }
        let result = (|| -> Result<T, String> {
            // Streaming carries on while Python and esptool download.
            let tool = setup::ensure(&state.esptool_dir, |e| emit_flash(&app, e)).map_err(|e| format!("setting up esptool: {e}"))?;
            let port = port
                .or_else(|| state.settings.lock().unwrap().port.clone())
                .or_else(|| current_usb_port(&state))
                .or_else(serial::detect_board)
                .ok_or("no single board found on USB: pick its port")?;
            if wifi::target(&port).is_some() {
                return Err("esptool needs the board on USB: plug it in with the cable".into());
            }
            // The window stays on this board while it's away, rather than
            // switching to another one.
            {
                let primary = state.primary.lock().unwrap().clone();
                let mut devices = state.devices.lock().unwrap();
                if devices.current(primary.as_deref()).and_then(|l| l.target.as_deref()) == Some(port.as_str()) {
                    devices.shown = Some(port.clone());
                }
            }
            // Only this port's session stops: the other boards carry on.
            let paused = state.manager.lock().unwrap().as_ref().is_none_or(|m| m.pause(&port));
            if !paused {
                resume(&state, &port);
                return Err(format!("{port} is still in use: try again"));
            }
            let result = job(&app, &tool, &port).map_err(|e| e.to_string());
            resume(&state, &port);
            result
        })();
        state.device_busy.store(false, Ordering::SeqCst);
        result
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|result| result)
}

fn start_bridge(app: &AppHandle, port: Option<String>) -> BoardManager {
    let handle = app.clone();
    let state = app.state::<AppState>();
    let config = BridgeConfig {
        port,
        transport: state.settings.lock().unwrap().transport,
        primary: state.primary.clone(),
        hub: state.hub.clone(),
        voice: state.voice.clone(),
        confirmations: state.confirmations.clone(),
        timers: state.timers.clone(),
        follow_pointer: state.follow_pointer.clone(),
        assistant: Some(state.assistant.clone()),
        ..Default::default()
    };
    // Every board found; a port in the settings pins one.
    BoardManager::spawn(config, None, move |event| on_bridge_event(&handle, &event))
}

/// Keep `event`, act on it, and forward it to the UI.
fn on_bridge_event(app: &AppHandle, event: &ManagerEvent) {
    let mut shown = event.target.is_none();
    if let Some(state) = app.try_state::<AppState>() {
        let primary = state.primary.lock().unwrap().clone();
        {
            let mut devices = state.devices.lock().unwrap();
            let before = devices.current(primary.as_deref()).and_then(|l| l.target.clone());
            devices.record(event);
            let after = devices.current(primary.as_deref()).and_then(|l| l.target.clone());
            // A board's going is shown when it was the one shown, or the last.
            let gone = matches!(event.event, BridgeEvent::Disconnected { .. });
            shown |= event.target == after || (gone && (event.target == before || devices.boards.is_empty()));
        }
        if let BridgeEvent::VoiceError { message } = &event.event {
            // Which sidecar failed: Piper's and llama.cpp's errors say so.
            let status = if message.starts_with("piper") {
                &state.tts_state
            } else if message.starts_with("llama-server") {
                &state.llm_state
            } else {
                &state.stt_state
            };
            *status.lock().unwrap() = ("error", Some(message.clone()));
        }
        // The words being said, from any board or the notch: the notch and
        // the conversation show them as they come.
        if let BridgeEvent::Hearing { text } = &event.event {
            let _ = app.emit("hearing", text);
        }
        // Touched on the board's inbox: what it's about opens here.
        if let BridgeEvent::NotificationOpened { url: Some(url), .. } = &event.event {
            let _ = assistant::open_link(url);
        }
        if matches!(event.event, BridgeEvent::Connected { .. } | BridgeEvent::Firmware { .. } | BridgeEvent::Disconnected { .. }) {
            let _ = app.emit("boards", state.devices.lock().unwrap().infos(primary.as_deref()));
        }
    }
    if shown {
        let _ = app.emit("bridge", event);
    }
    let _ = app.emit("manager", event);
}

/// The tray's tooltip (Yoru, and what's unread) and its menu (whose "do not
/// disturb" says whether it's on).
pub(crate) fn update_tray(app: &AppHandle) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else { return };
    let Some(state) = app.try_state::<AppState>() else { return };
    let labels = state.tray_labels.lock().unwrap().clone();
    let unread = state.assistant.inbox.unread();
    let tooltip = if unread == 0 { "Yoru".to_string() } else { format!("Yoru — {}", labels.unread.replace("{n}", &unread.to_string())) };
    let _ = tray.set_tooltip(Some(tooltip));
    let quiet = state.assistant.quiet_until().is_some();
    if let Ok(menu) = tray_menu(app, &labels, quiet) {
        let _ = tray.set_menu(Some(menu));
    }
}

fn show_main(app: &AppHandle) {
    // The window comes with its Dock icon, whatever it does in background.
    #[cfg(target_os = "macos")]
    let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.unminimize();
        let _ = win.set_focus();
    }
}

/// Close the window, leaving Yoru in the background.
fn hide_main(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
    apply_icons(app);
}

/// Where Yoru shows in background, as the user chose (This Mac in Settings).
#[derive(Clone, Copy, Serialize, Deserialize)]
struct AppIcons {
    /// In the menu bar (on by default).
    menu_bar: bool,
    /// In the Dock while the window is closed (off by default).
    dock: bool,
}

#[tauri::command]
fn app_icons(state: State<AppState>) -> AppIcons {
    let settings = state.settings.lock().unwrap();
    AppIcons { menu_bar: !settings.hide_menu_bar_icon, dock: settings.dock_in_background }
}

#[tauri::command]
fn set_app_icons(app: AppHandle, state: State<AppState>, icons: AppIcons) {
    {
        let mut settings = state.settings.lock().unwrap();
        settings.hide_menu_bar_icon = !icons.menu_bar;
        settings.dock_in_background = icons.dock;
    }
    state.save_settings();
    apply_icons(&app);
}

/// Show or hide the menu bar's Yoru, and the Dock icon if the window is
/// closed. With both off, opening the app again brings the window back.
fn apply_icons(app: &AppHandle) {
    let Some(state) = app.try_state::<AppState>() else { return };
    let (menu_bar, dock) = {
        let settings = state.settings.lock().unwrap();
        (!settings.hide_menu_bar_icon, settings.dock_in_background)
    };
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_visible(menu_bar);
    }
    #[cfg(target_os = "macos")]
    {
        let shown = app.get_webview_window("main").is_some_and(|w| w.is_visible().unwrap_or(false));
        let policy = if shown || dock { tauri::ActivationPolicy::Regular } else { tauri::ActivationPolicy::Accessory };
        let _ = app.set_activation_policy(policy);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = dock;
}

/// The menu bar's Yoru: his sphere and hands alone, tinted by macOS.
const TRAY_ICON: &[u8] = include_bytes!("../icons/tray-template.png");

fn tray_menu(app: &AppHandle, labels: &TrayLabels, quiet: bool) -> tauri::Result<Menu<tauri::Wry>> {
    let show = MenuItem::with_id(app, "show", &labels.show, true, None::<&str>)?;
    let dnd = MenuItem::with_id(app, "dnd", if quiet { &labels.resume } else { &labels.quiet }, true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", &labels.quit, true, None::<&str>)?;
    Menu::with_items(app, &[&show, &dnd, &quit])
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let menu = tray_menu(app, &TrayLabels::default(), false)?;
    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Yoru")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "show" => show_main(app),
            "dnd" => assistant::toggle_dnd(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = event {
                show_main(tray.app_handle());
            }
        });
    match tauri::image::Image::from_bytes(TRAY_ICON) {
        Ok(icon) => tray = tray.icon(icon).icon_as_template(true),
        Err(_) => {
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
        }
    }
    tray.build(app)?;
    update_tray(app);
    apply_icons(app);
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    yoru_core::hostlog::log_panics();
    instances::wait_for_predecessor();
    tauri::Builder::default()
        // Closing the window leaves the app in the tray; launching it again must
        // not start a second bridge fighting over the serial port.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !instances::on_relaunch(app, args.first().map(String::as_str)) {
                show_main(app);
            }
        }))
        .plugin(notch::plugin())
        .setup(|app| {
            // We hold the single instance now; older copies must let go of the port.
            instances::stop_strays();
            check_hardware();
            // The first screen read of a new build waits a minute for Vision's model.
            yoru_core::mac::warm();
            // mac_point's box, drawn in a window of this process.
            guide_box::install(app.handle());
            if let Some(me) = instances::SelfBinary::capture(app.handle()) {
                app.manage(me);
            }
            instances::watch_for_updates(app.handle().clone());
            if instances::start_hidden() {
                if let Some(win) = app.get_webview_window("main") {
                    let _ = win.hide();
                }
            }
            let settings_path = app.path().app_config_dir().ok().map(|d| d.join("settings.json"));
            let esptool_dir = app.path().app_local_data_dir()?.join("esptool");
            let settings: Settings = settings_path
                .as_ref()
                .and_then(|p| fs::read_to_string(p).ok())
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let port = settings.port.clone();
            let primary = Arc::new(Mutex::new(settings.primary.clone()));
            let follow_pointer = Arc::new(AtomicBool::new(!settings.ignore_pointer));
            let timers = Arc::new(Timers::open(timers::default_file()));
            let dir = assistant_mod::default_dir();
            let the_assistant = Arc::new(Assistant::open(dir.clone(), timers.clone()));
            the_assistant.tell_limits();
            the_assistant.adopt_routines(&settings.ui_language.clone().unwrap_or_else(|| yoru_core::intents::system_language().into()));
            let watchers = Arc::new(Watchers::open(dir.map(|d| d.join("watchers.json"))));
            let (hub, hub_error) = match Hub::start() {
                Ok(hub) => (Some(hub), None),
                Err(e) => (None, Some(e.to_string())),
            };
            app.manage(AppState {
                devices: Mutex::new(Devices {
                    host: Link { kind: "searching", ..Default::default() },
                    names: settings.names.clone(),
                    ..Default::default()
                }),
                manager: Mutex::new(None),
                settings: Mutex::new(settings),
                settings_path,
                primary,
                hub,
                hub_error,
                device_busy: AtomicBool::new(false),
                esptool_dir,
                voice: Arc::default(),
                timers,
                confirmations: Arc::default(),
                follow_pointer,
                assistant: the_assistant,
                watchers,
                services: assistant::Services::default(),
                tray_labels: Mutex::new(TrayLabels::default()),
                stt_state: Arc::new(Mutex::new(("off", None))),
                tts_state: Arc::new(Mutex::new(("off", None))),
                llm_state: Arc::new(Mutex::new(("off", None))),
                installing: Mutex::new(BTreeMap::new()),
                download: Mutex::new(None),
                cancel_download: AtomicBool::new(false),
                embedder: Mutex::default(),
                voiceprinter: yoru_core::voiceprint::Voiceprinter::new().map(Arc::new),
            });
            app.manage(notch::Notch::default());
            apply_voice(&app.state::<AppState>());
            let handle = app.handle();
            // A logout or `kill` quits like the tray's Quit, so the port is
            // released and the whisper-server sidecar stopped.
            let quitter = handle.clone();
            let _ = ctrlc::set_handler(move || quitter.exit(0));
            std::thread::spawn(permissions::log_state);
            first_login_item(&app.state::<AppState>());
            let notch_on = app.state::<AppState>().settings.lock().unwrap().notch;
            notch::apply(handle, notch_on);
            let manager = start_bridge(handle, port);
            *app.state::<AppState>().manager.lock().unwrap() = Some(manager);
            assistant::start(handle);
            meetings::start(handle);
            pocket::start(handle);
            meeting_watch::start(handle);
            #[cfg(target_os = "macos")]
            {
                let (on, audio) = {
                    let s = app.state::<AppState>().settings.lock().unwrap().clone();
                    (s.icloud, !s.icloud_text_only)
                };
                yoru_core::assistant::synced::MEETING_AUDIO.store(audio, Ordering::Relaxed);
                if on {
                    icloud::start(handle);
                }
            }
            build_tray(handle)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            // The window came forward: see what the other Macs did.
            #[cfg(target_os = "macos")]
            if let WindowEvent::Focused(true) = event {
                icloud::used_now();
                icloud::fetch_now();
            }
            // Keep streaming to the board when the window is closed.
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    api.prevent_close();
                    hide_main(window.app_handle());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            guide_box::guide_box,
            guide_box::guide_glass,
            notch::notch_content,
            notch::notch_geometry,
            notch::notch_talk,
            notch::notch_hush,
            notch::notch_release,
            permissions::permissions,
            permissions::request_permission,
            permissions::open_privacy,
            set_notch,
            open_at_login,
            set_open_at_login,
            icloud_status,
            set_icloud,
            set_icloud_audio,
            backup::data_export,
            backup::data_import,
            show_app,
            status, list_ports, set_port, set_transport, boards, show_board, set_primary, rename_board,
            wifi_info, wifi_scan, wifi_setup, wifi_enable, wifi_forget, wifi_pair,
            firmware_info, identify_board, flash_board,
            confirmations, confirm, mcp_info, claude_mcp,
            voice_info, set_voice, set_api_key, set_service_place, check_api_key, open_key_page, elevenlabs_voices, download_model, cancel_download, delete_model, install_engine,
            spoken_clips, spoken_audio, delete_spoken, clear_spoken, export_spoken,
            meetings::meeting_sources, meetings::meeting_calendar, meetings::meetings_list, meetings::meeting_active, meetings::meeting_start, meetings::meeting_stop,
            meetings::rename_meeting, meetings::delete_meeting, folders::folders, folders::create_folder, folders::rename_folder, folders::delete_folder, folders::move_to_folder, meetings::meeting_audio, meetings::open_audio_privacy,
            meetings::meeting_transcribe, meetings::meetings_transcribing, meetings::meeting_transcript, meetings::meeting_export, meetings::rename_speaker, meetings::meeting_summarize, meetings::meeting_summary, meetings::meeting_todos, meetings::set_meeting_todo, meetings::meeting_summarizers,
            meetings::meeting_settings, meetings::set_meeting_settings, meetings::meeting_model, meetings::meeting_model_download, meetings::meeting_import,
            pocket::pocket_status, pocket::pocket_sync, pocket::pocket_download, pocket::pocket_delete, pocket::pocket_pair, pocket::pocket_forget,
            pocket::pocket_settings, pocket::set_pocket_settings,
            board_voice, set_board_volume, set_board_wake_sound, set_board_wake_word, play_board_sound, test_voice,
            yoru_settings, yoru_set_setting, yoru_react, yoru_show_menu, yoru_clips, yoru_play_clip, yoru_stop_clip,
            timers_info, timer_tool, dismiss_timers,
            set_follow_pointer, set_board_follow_up, app_icons, set_app_icons, ui_language, set_ui_language, onboarding, set_onboarding, pointer_gaze,
            assistant::assistant_info, assistant::coding_active, assistant::coding_stop, assistant::ollama_models, assistant::provider_models, assistant::set_assistant_settings, assistant::set_do_not_disturb, assistant::ask, assistant::chat, assistant::context_use, assistant::forget_conversation, assistant::chat_title,
            assistant::chat_shot, assistant::set_chat_title, assistant::conversations, assistant::conversation, assistant::new_conversation, assistant::open_conversation, assistant::delete_conversation, assistant::rename_conversation,
            assistant::inbox, assistant::inbox_read, assistant::inbox_read_all, assistant::inbox_dismiss, assistant::inbox_clear, assistant::open_notification, assistant::open_web,
            assistant::memory_graph, assistant::memory_forget_voice,
            assistant::notes_views, assistant::note_text, assistant::note_write, assistant::note_new, assistant::note_archive,
            assistant::note_changes, assistant::notes_open, assistant::has_obsidian,
            assistant::tasks, assistant::put_task, assistant::remove_task, assistant::run_task_now,
            assistant::watchers, assistant::put_watcher, assistant::remove_watcher, assistant::run_watcher,
            assistant::connectors, assistant::connector_presets, assistant::add_connector, assistant::remove_connector, assistant::set_connector_enabled,
            assistant::set_tool_policy, assistant::login_connector, assistant::cancel_login, assistant::logout_connector, assistant::set_connector_secret,
        ])
        .build(tauri::generate_context!())
        .expect("failed to build the Yoru app")
        .run(|app, event| match event {
            tauri::RunEvent::Exit => {
                // A recording keeps what it has: its tracks are finalized first.
                if let Some(meetings) = app.try_state::<meetings::Meetings>() {
                    meetings.shutdown();
                }
                // Release the serial port before the process goes away.
                if let Some(state) = app.try_state::<AppState>() {
                    state.services.shutdown();
                    state.manager.lock().unwrap().take();
                    // Stops the whisper-server, Piper and llama-server sidecars,
                    // even if a reply being spoken still holds them.
                    let mut voice = state.voice.lock().unwrap();
                    voice.stt.take().inspect(|s| s.shutdown());
                    voice.tts.take().inspect(|t| t.shutdown());
                    voice.agent.take().inspect(|a| a.llm().shutdown());
                    drop(voice);
                    state.cancel_download.store(true, Ordering::SeqCst);
                    if let Some(hub) = &state.hub {
                        hub.set_unavailable("the Yoru app is quitting");
                    }
                }
            }
            // macOS: the Dock icon, or opening the app while it runs.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => {
                if !instances::on_relaunch(app, None) {
                    show_main(app);
                }
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The update offer compares the board against this; a merged image without it never offers one.
    /// Each image must be its own board's: the app refuses to flash it otherwise.
    #[test]
    fn bundled_firmware_reports_its_version() {
        let versions = [
            (BoardKind::Yoru, include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../firmware/yoru/version.txt"))),
        ];
        for (kind, want) in versions {
            let info = firmware::check_image(kind, firmware_for(kind)).unwrap();
            assert_eq!(info.version, want.trim(), "{kind}: rebuild the firmware (idf.py build merge-bin), then tools/fetch_firmware.sh");
        }
    }

    fn event(target: Option<&str>, board: Option<&str>, event: BridgeEvent) -> ManagerEvent {
        ManagerEvent { target: target.map(str::to_string), board: board.map(str::to_string), board_kind: Some(BoardKind::Yoru), event }
    }

    #[test]
    fn each_board_keeps_its_own_record() {
        let mut devices = Devices::default();
        devices.record(&event(None, None, BridgeEvent::Waiting { reason: "board not found on USB".into() }));
        assert_eq!(devices.host.kind, "searching");
        devices.record(&event(Some("/dev/a"), None, BridgeEvent::Connected { port: "/dev/a".into() }));
        devices.record(&event(Some("/dev/b"), Some("bb"), BridgeEvent::Connected { port: "/dev/b".into() }));
        devices.record(&event(Some("/dev/a"), Some("aa"), BridgeEvent::BoardLog { line: "hi".into() }));
        assert_eq!(devices.find("aa").unwrap().logs, ["hi"]);
        assert!(devices.find("/dev/b").unwrap().logs.is_empty());
        // The first connected, unless the primary one is there.
        assert_eq!(devices.current(None).unwrap().id.as_deref(), Some("aa"));
        assert_eq!(devices.current(Some("bb")).unwrap().id.as_deref(), Some("bb"));
        // The board picked in the switcher wins over both, and is waited for while it's away.
        devices.shown = Some("/dev/a".into());
        assert_eq!(devices.current(Some("bb")).unwrap().id.as_deref(), Some("aa"));
        devices.shown = Some("/dev/flashing".into());
        assert!(devices.current(Some("bb")).is_none());
        devices.shown = None;
        let infos = devices.infos(Some("bb"));
        assert_eq!(infos.iter().map(|i| (i.primary, i.current)).collect::<Vec<_>>(), [(false, false), (true, true)]);
        // Gone: the other one is shown; the last one gone, the host says so.
        let gone = || BridgeEvent::Disconnected { port: String::new(), reason: "unplugged".into(), permission_denied: false };
        devices.record(&event(Some("/dev/a"), Some("aa"), gone()));
        assert_eq!(devices.current(None).unwrap().id.as_deref(), Some("bb"));
        devices.record(&event(Some("/dev/b"), Some("bb"), gone()));
        assert!(devices.current(None).is_none());
        assert_eq!((devices.host.kind, devices.host.message.as_deref()), ("offline", Some("unplugged")));
    }
}

/// Unix time in ms.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}
