//! `yoru`: Yoru, the personal assistant with a body on the desk, from the
//! command line. Without a subcommand it keeps the board connected, answers
//! what it hears, delivers the inbox and runs the watchers and the recap.
//!
//! Close `idf.py monitor` first: it owns the same serial port.
//!
//!   yoru                          # connect the board and run (the app does the same)
//!   yoru --stt --tts              # ...and talk with it, with spoken replies
//!   yoru cloud key groq           # Yoru's brain, free with daily limits: a Groq API key (read from stdin)
//!   yoru cloud key anthropic      # ...or Claude, paid and the best: an Anthropic API key (or openai: GPT, paid)
//!   yoru cloud key bedrock        # ...or Claude on Amazon Bedrock (an API key), in a region:
//!   yoru cloud place bedrock eu-west-1   # (azure: Claude on Microsoft Foundry, its resource's name)
//!   yoru settings provider groq   # which brain (anthropic, openai, groq, ollama, auto); groq_model openai/gpt-oss-20b
//!   yoru settings ollama_model qwen3:8b   # a model on this computer, through Ollama: no key
//!   yoru ask "che email ho?"      # ask the assistant, as if said to the board
//!   yoru inbox                    # the notifications (also: inbox read ID, dismiss ID, clear)
//!   yoru memory                   # what Yoru knows about you (also: memory forget ID, memory remember SECTION TEXT)
//!   yoru watch                    # the watchers (also: watch add-task NAME MINUTES TASK, watch run ID, watch remove ID)
//!   yoru recap                    # the morning recap, now
//!   yoru connectors presets       # services Yoru can connect to (also: add, login, tools, call)
//!   yoru tools                    # list the board's tools
//!   yoru call react --name happy
//!   yoru mcp                      # MCP server on stdio, for any MCP client (Claude Code, Claude Desktop...)
//!   yoru models download small    # a Whisper model, for `yoru --stt`
//!   yoru piper install            # Piper, for `yoru --tts` (needs Python 3)
//!   yoru say "Ciao!"              # speak through a running bridge's speaker
//!   yoru timer 10m pasta          # a timer the board rings

mod connectors_cmd;

use std::process::ExitCode;
use std::collections::HashSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use clap::{Parser, Subcommand};
use yoru_core::assistant::{self, Assistant, Brain, Channel, TaskHost, watchers::{self, Watcher, Watchers, WatchKind}};
use yoru_core::bridge::{self, BridgeConfig, BridgeEvent, ManagerEvent, Transport};
use yoru_core::cloud::{self, CloudRef, Provider};
use yoru_core::hardware::{self, Hardware};
use yoru_core::models::{self, Kind, Model};
use yoru_core::tts::{self, Tts, TtsConfig};
use yoru_core::stt::{self, Stt, SttConfig, SttEngine, SttLanguage};
use yoru_core::llm::{self, Llm, LlmConfig, LocalLlm};
use yoru_core::timers::{self, Timers};
use yoru_core::voice::{self, VoiceConfig};
use yoru_core::wifi;
use yoru_core::{Agent, Board, BoardFirmware, Hub, Snapshot, Tool, Toolbox, intents, mcp, serial};
use serde_json::{Map, Value, json};

#[derive(Parser)]
#[command(name = "yoru", version, about = "Yoru, the personal assistant with a body on the desk", args_conflicts_with_subcommands = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Serial port, or `wifi` for the board set up with `yoru wifi set`
    /// (default: as --transport says)
    #[arg(long, env = "YORU_PORT")]
    port: Option<String>,
    /// Which board the commands talk to when several are connected: its id
    /// (see `boards`), or its kind (yoru)
    #[arg(long, global = true, env = "YORU_BOARD")]
    board: Option<String>,
    /// Without --port: auto (USB when the board is plugged in, otherwise
    /// WiFi), usb or wifi
    #[arg(long, default_value = "auto", value_parser = parse_transport)]
    transport: Transport,
    /// Milliseconds between snapshots
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(200..))]
    interval_ms: u64,
    /// List serial ports and exit
    #[arg(long)]
    list_ports: bool,
    /// Do not print a line per snapshot
    #[arg(long, short)]
    quiet: bool,
    /// Don't send the mouse pointer to Yoru's eyes: they look about on their own
    #[arg(long)]
    no_follow_pointer: bool,
    /// Save each utterance the board streams after its wake word as a WAV
    /// file, in DIR or in `voice/` in the data folder
    #[arg(long, value_name = "DIR", num_args = 0..=1, default_missing_value = "")]
    voice_dump: Option<std::path::PathBuf>,
    /// Transcribe what the board hears with whisper.cpp (`whisper-server` on
    /// the PATH): a model from `yoru models` (default: small), a ggml
    /// model file, or a cloud model (`groq:whisper-large-v3-turbo`)
    #[arg(long, value_name = "MODEL|FILE", num_args = 0..=1, default_missing_value = "small")]
    stt: Option<String>,
    /// Language to transcribe in: auto (Italian or English), it or en
    #[arg(long, default_value = "auto")]
    stt_language: SttLanguage,
    /// Answer voice commands out loud through the board's speaker, with
    /// Piper (`yoru piper install`) and the downloaded voices
    #[arg(long)]
    tts: bool,
    /// A voice from `yoru models` for its language, instead of the
    /// default one (repeat for Italian and English); a cloud one like
    /// `groq:hannah` too, or a voice of an ElevenLabs account for both
    /// (`elevenlabs:voice/<voice_id>`)
    #[arg(long, value_name = "VOICE", requires = "tts")]
    tts_voice: Vec<String>,
    /// After a spoken answer, don't listen for a few seconds more without
    /// the wake word
    #[arg(long, requires = "tts")]
    no_follow_up: bool,
    /// Don't keep the downloaded models loaded: those standing in for cloud
    /// ones start when they're needed, one that stops when it's next asked
    #[arg(long)]
    no_keep_warm: bool,
    #[command(flatten)]
    llm: LlmArgs,
}

#[derive(clap::Args, Clone)]
struct LlmArgs {
    /// Understand voice commands with a local language model (llama.cpp's
    /// `llama-server` on the PATH): a model from `yoru models`, a GGUF
    /// file, or a cloud model (`groq:openai/gpt-oss-20b`). Without it, a few
    /// fixed phrases are understood
    #[arg(long, value_name = "MODEL|FILE", num_args = 0..=1, default_missing_value = models::DEFAULT_LLM)]
    llm: Option<String>,
    /// Layers of the language model on the GPU; 0 runs it on the CPU
    /// (default: as many as fit)
    #[arg(long, value_name = "N")]
    llm_gpu_layers: Option<u32>,
}

/// Talk to the board's tools. While the app or a running `yoru` runs,
/// these go through it; otherwise they open the port for the call.
#[derive(Subcommand)]
enum Command {
    /// List the tools the board offers
    Tools {
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
        /// Print the full `tools/list` result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Call a board tool: `call react --name happy`, or
    /// `call react '{"name":"happy"}'`
    Call {
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
        /// Print the full result as JSON
        #[arg(long)]
        json: bool,
        tool: String,
        /// Arguments: one JSON object, or `--name value` pairs (values that
        /// parse as JSON, like numbers, are sent as such)
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Run an MCP server on stdin/stdout with the board's tools plus
    /// notify, speak and the timers. Add it to Claude Code with
    /// `claude mcp add yoru -- yoru mcp`
    Mcp {
        /// Used only when neither the app nor a running `yoru` is running
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
    },
    /// List the Whisper models for `--stt` and the voices for `--tts`, or
    /// download or remove one
    Models {
        #[command(subcommand)]
        action: Option<ModelsAction>,
    },
    /// List the online services and whether each has an API key, or set one
    Cloud {
        #[command(subcommand)]
        action: Option<CloudAction>,
    },
    /// Show whether Piper (text-to-speech, for `--tts`) is installed, or install it
    Piper {
        #[command(subcommand)]
        action: Option<EngineAction>,
    },
    /// Ask Yoru the assistant, as if said to the board: it uses your
    /// services, the web (on Claude) and the board, and prints its answer. With --llm, a
    /// local language model answers instead, with the board's tools only
    Ask {
        /// What to ask; more than one are asked in turn, in one conversation
        #[arg(required = true)]
        text: Vec<String>,
        /// Asked as if spoken (short answers said aloud), not typed
        #[arg(long)]
        voice: bool,
        /// it or en (default: what the text looks like)
        #[arg(long)]
        language: Option<String>,
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
        #[command(flatten)]
        llm: LlmArgs,
    },
    /// The inbox: `inbox` lists it, `inbox read ID`, `inbox dismiss ID`,
    /// `inbox clear`
    Inbox {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// What Yoru knows about you: `memory` prints it, `memory forget ID...`
    /// (a fact's id, as `f12`), `memory remember SECTION TEXT`
    Memory {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// The watchers: `watch` lists them; `watch add-task NAME MINUTES TASK`,
    /// `watch add-tool NAME MINUTES TOOL [JSON]`, `watch run ID`,
    /// `watch on|off ID`, `watch remove ID`
    Watch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Give the morning recap now (the `morning-recap` scheduled task)
    Recap,
    /// Yoru's connectors to your services (MCP servers): list, presets, add,
    /// login, tools, call…
    Connectors {
        #[command(subcommand)]
        action: connectors_cmd::Action,
    },
    /// The assistant's settings: `settings` prints them, `settings KEY VALUE`
    /// changes one (name, provider: anthropic, bedrock, azure, openai, google, groq,
    /// ollama or auto; model: Claude's; bedrock_model, azure_model (Foundry's
    /// deployment), openai_model, google_model, groq_model, ollama_model; effort,
    /// task_effort, web_search: Claude only; think: Ollama only; recap,
    /// recap_at, recap_weekdays_only, quiet, quiet_from, quiet_to)
    Settings {
        key: Option<String>,
        value: Option<String>,
    },
    /// Timers, reminders and a pomodoro, rung by the board while the app or
    /// `yoru` runs: `timer` lists them, `timer 10m [label]`
    /// (or 90s, 1h30m, 25 for minutes) starts one, `timer cancel|pause|resume
    /// [label|all]`, `timer remind 17:30|20m <text>`, `timer pomodoro [stop |
    /// WORK BREAK ROUNDS]`
    Timer {
        /// it or en: what the board says when it's up (default: the system's)
        #[arg(long)]
        language: Option<String>,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// The board's WiFi: `wifi` shows it, `wifi scan` lists
    /// the networks it sees, `wifi set SSID` joins one and pairs this
    /// computer (over USB; the password is read from stdin), `wifi on|off`,
    /// `wifi pair` pairs this computer with a board set up from another one,
    /// `wifi forget`. Then `yoru --transport wifi` runs over it
    Wifi {
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
        #[command(subcommand)]
        action: Option<WifiAction>,
    },
    /// List the boards connected: through the app or a running `yoru`, or
    /// the one on the port
    Boards {
        #[arg(long, env = "YORU_PORT")]
        port: Option<String>,
        /// Print them as JSON
        #[arg(long)]
        json: bool,
    },
    /// Speak through the board's speaker. Needs the app with spoken replies
    /// on, or `yoru --tts`, running
    Say {
        text: String,
        /// it or en (default: what the text looks like)
        #[arg(long)]
        language: Option<String>,
    },
}

#[derive(Subcommand)]
enum WifiAction {
    /// The networks the board sees, strongest first
    Scan,
    /// Join network SSID and pair this computer; the password comes from
    /// stdin (an empty line for an open network)
    Set { ssid: String },
    /// Turn the board's WiFi on, on the network it has
    On,
    /// Turn the board's WiFi off, keeping its network
    Off,
    /// Pair this computer with a board whose WiFi is set up already
    Pair,
    /// The board forgets its network and its key
    Forget,
}

fn parse_transport(s: &str) -> Result<Transport, String> {
    match s {
        "auto" => Ok(Transport::Auto),
        "usb" => Ok(Transport::Usb),
        "wifi" => Ok(Transport::Wifi),
        _ => Err("auto, usb or wifi".into()),
    }
}

#[derive(Subcommand)]
enum EngineAction {
    /// Create a virtualenv in the data folder and pip install the engine into it
    Install {
        /// The Python 3 to create it with (default: python3 on the PATH, or
        /// the newest python3.N the engine supports)
        #[arg(long)]
        python: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand)]
enum CloudAction {
    /// Save a provider's API key in the data folder, read from stdin
    /// so it stays out of the shell's history (its environment variable,
    /// like GROQ_API_KEY, wins over it)
    Key {
        /// groq
        provider: String,
        /// Forget the saved key instead
        #[arg(long)]
        forget: bool,
    },
    /// Save where a service is: Amazon Bedrock's AWS region (bedrock,
    /// us-east-1 if unset) or Microsoft Foundry's resource (azure: its
    /// name, or the deployment's Target URI). AWS_REGION and
    /// ANTHROPIC_FOUNDRY_RESOURCE win over it
    Place {
        /// bedrock or azure
        provider: String,
        /// The region or resource; none forgets the saved one
        place: Option<String>,
    },
}

#[derive(Subcommand)]
enum ModelsAction {
    /// Download a model and check its SHA-256
    Download { id: String },
    /// Delete a downloaded model
    Remove { id: String },
}

/// `--board`, for every command that reaches a board.
static BOARD: OnceLock<Option<String>> = OnceLock::new();

fn main() -> ExitCode {
    yoru_core::hostlog::log_panics();
    let args = Args::parse();
    let _ = BOARD.set(args.board.clone());
    match args.command {
        Some(Command::Boards { port, json }) => return boards(port, json),
        Some(Command::Tools { port, json }) => return tools(port, json),
        Some(Command::Call { port, json, tool, args }) => return call(port, json, &tool, &args),
        Some(Command::Models { action }) => return models_command(action),
        Some(Command::Cloud { action }) => return cloud_command(action),
        Some(Command::Piper { action }) => return engine_command(tts::Engine::Piper, action),
        Some(Command::Ask { text, voice, language, port, llm }) => return ask(&text, voice, language.as_deref(), port, &llm),
        Some(Command::Inbox { args }) => return inbox_command(&args),
        Some(Command::Memory { args }) => return memory_command(&args),
        Some(Command::Watch { args }) => return watch_command(&args),
        Some(Command::Recap) => return recap(),
        Some(Command::Connectors { action }) => return connectors_cmd::run(action),
        Some(Command::Settings { key, value }) => return settings_command(key.as_deref(), value.as_deref()),
        Some(Command::Say { text, language }) => {
            return match board(None).say(&text, language.as_deref()) {
                Ok(r) => {
                    println!("{}", serde_json::to_string(&r).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(e) => {
                    eprintln!("{e}");
                    ExitCode::FAILURE
                }
            };
        }
        Some(Command::Timer { language, args }) => return timer(language.as_deref(), &args),
        Some(Command::Wifi { port, action }) => return wifi_command(port, action),
        Some(Command::Mcp { port }) => {
            return match mcp::serve_stdio(port) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("mcp: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        None => {}
    }
    if args.list_ports {
        for p in serial::list_ports() {
            let mark = if p.is_board { "  <- Yoru?" } else { "" };
            println!("{:<24} {:04x}:{:04x}  {}{mark}", p.name, p.vid, p.pid, p.product.unwrap_or_default());
        }
        return ExitCode::SUCCESS;
    }
    let stt = match args.stt.as_deref().map(|m| stt_config(m, args.stt_language)) {
        None => None,
        Some(Ok(config)) => Some(warm(Stt::new(config).with_fallback(stt::local_fallback()).kept_warm(!args.no_keep_warm), Stt::rewarm)),
        Some(Err(why)) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    let tts = match args.tts.then(|| tts_config(&args.tts_voice)) {
        None => None,
        Some(Ok(config)) => Some(warm(Tts::new(config).kept_warm(!args.no_keep_warm), Tts::rewarm)),
        Some(Err(why)) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    let agent = match args.llm.llm.is_some().then(|| agent(&args.llm, true, !args.no_keep_warm)) {
        None => None,
        Some(Ok(agent)) => Some(agent),
        Some(Err(why)) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    // Lets `yoru mcp` and `yoru call` use the board while this runs.
    let timers = Arc::new(Timers::open(timers::default_file()));
    let the_assistant = Arc::new(Assistant::open(assistant::default_dir(), timers.clone()));
    the_assistant.adopt_routines(yoru_core::intents::system_language());
    let _connectors = start_connectors(&the_assistant, None);
    let hub = Hub::start().inspect_err(|e| eprintln!("not sharing the board with other processes: {e}")).ok();
    let config = BridgeConfig {
        port: args.port,
        transport: args.transport,
        interval: Duration::from_millis(args.interval_ms),
        hub,
        voice: Arc::new(Mutex::new(VoiceConfig {
            dump_dir: args.voice_dump.map(|d| if d.as_os_str().is_empty() { voice::default_dump_dir().unwrap_or(d) } else { d }),
            stt,
            tts,
            agent,
            follow_up: !args.no_follow_up,
            intent: None,
            turn: None,
            language: None,
            live: None,
            voiceprint: None,
        })),
        confirmations: Arc::default(),
        timers: timers.clone(),
        follow_pointer: Arc::new(AtomicBool::new(!args.no_follow_pointer)),
        primary: Arc::default(),
        assistant: Some(the_assistant.clone()),
    };
    let stop = Arc::new(AtomicBool::new(false));
    if !the_assistant.is_ready() {
        eprintln!("no brain: Yoru can't think or watch anything yet (yoru cloud key groq, free, yoru cloud key anthropic or openai, or yoru settings provider ollama)");
    }
    // The watchers and the scheduled tasks, on their own thread.
    let scheduler = {
        let (assistant, watchers, stop) = (the_assistant.clone(), Arc::new(Watchers::open(watchers_file())), stop.clone());
        thread::spawn(move || {
            watchers::run_scheduler(&assistant, &watchers, &TaskHost, &|| Box::new(TaskHost), &stop, &|e| match e {
                watchers::ScheduleEvent::Watched { id, told, error: None } if told > 0 => println!("watcher {id}: {told} new"),
                watchers::ScheduleEvent::Watched { id, error: Some(e), .. } => eprintln!("watcher {id}: {e}"),
                watchers::ScheduleEvent::Task { id, error: None } => println!("task {id} done"),
                watchers::ScheduleEvent::Task { id, error: Some(e) } => eprintln!("task {id}: {e}"),
                _ => {}
            })
        })
    };
    // Ctrl-C ends the loop, so the whisper-server sidecar is stopped too.
    {
        let stop = stop.clone();
        let _ = ctrlc::set_handler(move || stop.store(true, Ordering::Relaxed));
    }
    let fatal = Arc::new(AtomicBool::new(false));
    let quiet = args.quiet;
    let sink = {
        let stop = stop.clone();
        let fatal = fatal.clone();
        let seen = Mutex::new(HashSet::new());
        Arc::new(move |event: ManagerEvent| {
            let tag = board_tag(&seen, &event);
            match event.event {
                BridgeEvent::Waiting { reason } => eprintln!("{tag}{reason}, retrying (or pass --port)"),
                BridgeEvent::Connected { port } => println!("{tag}streaming to {port}"),
                BridgeEvent::Snapshot { snapshot, sent } if !quiet => {
                    println!("{tag}{}{}", summary(&snapshot), if sent { "" } else { "  (not sent)" })
                }
                BridgeEvent::Snapshot { .. } => {}
                BridgeEvent::BoardLog { line } => eprintln!("{tag}board: {line}"),
                BridgeEvent::Wake { word, volume_db } => match volume_db {
                    Some(db) => println!("{tag}wake word \"{word}\" ({db:.0} dBFS)"),
                    None => println!("{tag}wake word \"{word}\""),
                },
                BridgeEvent::VoiceState { state } if !quiet => println!("{tag}voice: {state}"),
                BridgeEvent::VoiceState { .. } => {}
                BridgeEvent::Transcript { id, transcript: Some(t) } => {
                    println!("{tag}utterance {id} [{}, {:.1} s]: {}", t.language, t.elapsed_ms as f64 / 1000.0, t.text)
                }
                BridgeEvent::Transcript { id, transcript: None } => println!("{tag}utterance {id}: no words"),
                BridgeEvent::VoiceError { message } => eprintln!("{tag}{message}"),
                BridgeEvent::Reply { id, text, actions, by, elapsed_ms, .. } => {
                    for a in actions {
                        println!("{tag}utterance {id}: {a}");
                    }
                    println!("{tag}utterance {id}: reply ({by}, {elapsed_ms} ms): {text}")
                }
                BridgeEvent::Spoken { id, spoken } => println!(
                    "utterance {id}: spoken, first audio after {} ms, {:.1} s played ({}{})",
                    spoken.first_audio_ms,
                    spoken.played_ms as f64 / 1000.0,
                    spoken.reason,
                    if spoken.underruns + spoken.lost > 0 { format!(", {} underruns, {} frames lost", spoken.underruns, spoken.lost) } else { String::new() }
                ),
                BridgeEvent::Listening { id, trigger } => println!("{tag}utterance {id}: listening ({trigger})"),
                BridgeEvent::Hearing { .. } => {}
                BridgeEvent::Utterance { utterance: u, duration_ms, peak_db, wav } => println!(
                    "utterance {}: {:.1} s, {}{}{}{}",
                    u.id,
                    duration_ms as f64 / 1000.0,
                    u.reason.replace('_', " "),
                    if u.speech || u.reason == "no_speech" { "" } else { ", no speech" },
                    peak_db.map(|db| format!(", peak {db:.0} dBFS")).unwrap_or_default(),
                    match (u.lost_frames, wav) {
                        (0, None) => String::new(),
                        (0, Some(w)) => format!(" -> {w}"),
                        (n, None) => format!(", {n} frames lost"),
                        (n, Some(w)) => format!(", {n} frames lost -> {w}"),
                    }
                ),
                BridgeEvent::Confirmations { cards } => {
                    for card in cards {
                        println!("{tag}asks: {} ({}): allow or deny on the board", card.tool, card.text);
                    }
                }
                BridgeEvent::TimerFired { text, error: None, .. } => println!("{tag}timer: {text}"),
                BridgeEvent::TimerFired { text, error: Some(e), .. } => println!("{tag}timer: {text} (not said: {e})"),
                BridgeEvent::Notified { id, error: None } => println!("{tag}notification {id} on the board"),
                BridgeEvent::Notified { id, error: Some(e) } => eprintln!("{tag}notification {id}: {e}"),
                BridgeEvent::NotificationOpened { url, .. } => {
                    if let Some(url) = url {
                        open_url(&url);
                    }
                }
                BridgeEvent::Firmware { firmware } => match firmware {
                    BoardFirmware::Version { kind, version, .. } => println!("{tag}board runs {kind} firmware {version}"),
                    BoardFirmware::Missing => eprintln!("{tag}board has no firmware: flash it from the app"),
                },
                BridgeEvent::Disconnected { port, reason, permission_denied } => {
                    eprintln!("{tag}{port}: {reason}");
                    if permission_denied {
                        eprintln!("{tag}{}", permission_hint(&port));
                        fatal.store(true, Ordering::Relaxed);
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
        })
    };
    // Every board found; --port pins one.
    bridge::run_manager(&config, None, &stop, sink);
    // A reply still being spoken holds the sidecars too: stop them anyway.
    let voice = config.voice.lock().unwrap();
    voice.stt.iter().for_each(|s| s.shutdown());
    voice.tts.iter().for_each(|t| t.shutdown());
    voice.agent.iter().for_each(|a| a.llm().shutdown());
    drop(voice);
    let _ = scheduler.join();
    if fatal.load(Ordering::Relaxed) { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

/// `--llm qwen3.5-4b` (a model from `yoru models`) or `--llm path/to/model.gguf`.
fn llm_config(args: &LlmArgs) -> Result<LlmConfig, String> {
    let model = args.llm.as_deref().unwrap_or(models::DEFAULT_LLM);
    if cloud::is_cloud_id(model) {
        return cloud::Client::new(model, Kind::Llm).map(LlmConfig::Cloud);
    }
    let server = llm::find_server().ok_or("llama-server not found: install llama.cpp (brew install llama.cpp)")?;
    let path = match Model::by_id(model) {
        Some(m) if m.kind == Kind::Llm && m.is_installed() => m.path().ok_or("no data folder for the models")?,
        Some(m) if m.kind == Kind::Llm => return Err(format!("the {model} model isn't downloaded: yoru models download {model}")),
        _ if std::path::Path::new(model).is_file() => model.into(),
        _ => {
            let ids: Vec<&str> = Model::of_kind(Kind::Llm).map(|m| m.id).collect();
            return Err(format!("{model}: not a language model ({}) or a GGUF file", ids.join(", ")));
        }
    };
    Ok(LlmConfig::Local(LocalLlm { server, model: path, gpu_layers: args.llm_gpu_layers }))
}

/// The voice agent; with `fallback`, a cloud model's limits are answered by
/// a downloaded one (not while evaluating it).
/// With `keep_warm`, its local servers start again whenever they stop ([`Llm::kept_warm`]).
fn agent(args: &LlmArgs, fallback: bool, keep_warm: bool) -> Result<Arc<Agent>, String> {
    let llm = Llm::new(llm_config(args)?).with_fallback(fallback.then(llm::local_fallback).flatten()).kept_warm(keep_warm);
    Ok(Arc::new(Agent::new(warm(llm, Llm::rewarm))))
}

/// `sidecar` shared, with its servers started again whenever they stop
/// while it's [kept warm](Stt::kept_warm).
fn warm<T: Send + Sync + 'static, E: 'static>(sidecar: T, rewarm: fn(&T) -> Result<(), E>) -> Arc<T> {
    let sidecar = Arc::new(sidecar);
    yoru_core::keep_warm(&sidecar, move |s| drop(rewarm(s)));
    sidecar
}

/// The board's tools for `yoru ask`, through a running bridge or the port.
struct BoardTools {
    board: Board,
    language: String,
}

impl Toolbox for BoardTools {
    fn tools(&self) -> Vec<Tool> {
        voice::voice_tools(self.board.list_tools().unwrap_or_default())
    }

    fn call(&self, name: &str, arguments: &Value) -> Result<String, String> {
        if Timers::tools().iter().any(|t| t.name == name) {
            return self.board.timer_tool(name, arguments, &self.language);
        }
        let result = self.board.call_tool(name, arguments.clone()).map_err(|e| e.to_string())?;
        match (result.is_error, name, &result.structured_content) {
            (true, ..) => Err(result.text()),
            (false, "get_state", Some(state)) => Ok(voice::trim_state(state).to_string()),
            _ => Ok(result.text()),
        }
    }
}

/// "10m", "90s", "1h30m", "25" (minutes).
fn parse_span(s: &str) -> Option<u64> {
    if let Ok(min) = s.parse::<f64>() {
        return (min > 0.0).then(|| (min * 60.0).round() as u64);
    }
    let (mut total, mut num) = (0u64, String::new());
    for c in s.chars() {
        match c {
            '0'..='9' => num.push(c),
            'h' | 'm' | 's' => {
                let n: u64 = num.parse().ok()?;
                num.clear();
                total += n * match c {
                    'h' => 3600,
                    'm' => 60,
                    _ => 1,
                };
            }
            _ => return None,
        }
    }
    (num.is_empty() && total > 0).then_some(total)
}

fn timer(language: Option<&str>, args: &[String]) -> ExitCode {
    let language = language.unwrap_or(intents::system_language());
    let rest = |from: usize| args.get(from..).unwrap_or_default().join(" ");
    let first = args.first().map(String::as_str);
    let (tool, arguments) = match first {
        None | Some("list" | "ls") => ("get_timers", json!({})),
        Some(action @ ("cancel" | "pause" | "resume" | "stop")) => {
            let action = if action == "stop" { "cancel" } else { action };
            let which = rest(1);
            ("control_timer", if which.is_empty() { json!({"action": action}) } else { json!({"action": action, "which": which}) })
        }
        Some("remind") => {
            let when = args.get(1).map(String::as_str).unwrap_or_default();
            let text = rest(2);
            match (timers::parse_clock(when).filter(|_| when.contains([':', '.'])), parse_span(when)) {
                (Some(at), _) => ("set_reminder", json!({"text": text, "at": timers::clock_text(at)})),
                (None, Some(secs)) => ("set_reminder", json!({"text": text, "in_minutes": secs as f64 / 60.0})),
                (None, None) => {
                    eprintln!("usage: yoru timer remind 17:30|20m <text>");
                    return ExitCode::FAILURE;
                }
            }
        }
        Some("pomodoro") => match args.get(1).map(String::as_str) {
            Some("stop") => ("pomodoro", json!({"action": "stop"})),
            _ => {
                let n = |i: usize, default: u64| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(default);
                ("pomodoro", json!({"action": "start", "work_minutes": n(1, 25), "break_minutes": n(2, 5), "rounds": n(3, 4)}))
            }
        },
        Some(span) => match parse_span(span) {
            Some(secs) => {
                let label = rest(1);
                ("set_timer", if label.is_empty() { json!({"seconds": secs}) } else { json!({"seconds": secs, "label": label}) })
            }
            None => {
                eprintln!("unknown timer command `{span}`: see yoru timer --help");
                return ExitCode::FAILURE;
            }
        },
    };
    let board = board(None);
    match board.timer_tool(tool, &arguments, language) {
        Ok(text) if tool == "get_timers" => {
            let list: Value = serde_json::from_str(&text).unwrap_or_default();
            let timers = list["timers"].as_array().cloned().unwrap_or_default();
            if timers.is_empty() {
                println!("no timers");
            }
            for t in timers {
                let left = t["left_s"].as_u64().unwrap_or(0);
                let name = t["label"].as_str().map(|l| format!(" {l}")).unwrap_or_default();
                let ends = t["ends_at"].as_str().map(|e| format!(", ends {e}")).unwrap_or_default();
                println!("{}{name}: {}:{:02}:{:02} left of {} s ({}{ends})", t["kind"].as_str().unwrap_or(""), left / 3600, left % 3600 / 60, left % 60, t["total_s"], t["state"].as_str().unwrap_or(""));
            }
            if board.last_route() != Some(yoru_core::Route::Hub) {
                eprintln!("(the app isn't running: these ring once it, or `yoru`, runs)");
            }
            ExitCode::SUCCESS
        }
        Ok(text) => {
            println!("{text}");
            if board.last_route() != Some(yoru_core::Route::Hub) {
                eprintln!("(the app isn't running: it rings once the app, or `yoru`, runs)");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn ask(texts: &[String], voice: bool, language: Option<&str>, port: Option<String>, args: &LlmArgs) -> ExitCode {
    if args.llm.is_some() {
        return ask_local(&texts.join(" "), language, port, args);
    }
    let assistant = open_assistant();
    let _connectors = start_connectors(&assistant, Some(Duration::from_secs(10)));
    let host = CliHost { board: board(port) };
    let channel = if voice { Channel::Voice } else { Channel::Text };
    for text in texts {
        let language = language.unwrap_or_else(|| intents::guess_language(text));
        match assistant.respond(text, Some(language), channel, &host) {
            Ok(reply) => {
                for a in &reply.actions {
                    eprintln!("{}{}: {}", a.tool, if a.ok { "" } else { " failed" }, a.summary);
                }
                println!("{}", reply.text);
                eprintln!("{} in {:.1} s", reply.model, reply.elapsed_ms as f64 / 1000.0);
            }
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

/// What the assistant does from the command line: the board through a
/// running app or `yoru`, or the port; Allow or Deny asked on the terminal.
struct CliHost {
    board: Board,
}

impl assistant::Host for CliHost {
    fn board_tools(&self) -> Vec<Tool> {
        self.board.list_tools().unwrap_or_default().into_iter().filter(|t| !yoru_core::BoardKind::hub_only(&t.name) && t.name != "set_mic").collect()
    }

    fn call_board(&self, name: &str, arguments: &Value) -> Result<String, String> {
        let result = self.board.call_tool(name, arguments.clone()).map_err(|e| e.to_string())?;
        if result.is_error { Err(result.text()) } else { Ok(result.text()) }
    }

    fn confirm(&self, title: &str, _text: &str, detail: &str) -> Option<bool> {
        eprintln!("Yoru wants to {title}:\n{detail}\nAllow? [y/N] ");
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer).ok()?;
        Some(matches!(answer.trim(), "y" | "Y" | "yes" | "s" | "si" | "sì"))
    }
}

fn open_assistant() -> Assistant {
    let assistant = Assistant::open(assistant::default_dir(), Arc::new(Timers::open(timers::default_file())));
    assistant.adopt_routines(yoru_core::intents::system_language());
    assistant
}

/// Start the connectors and hand their tools to `assistant`; with `wait`,
/// give each one that long to connect first (for a single question).
fn start_connectors(assistant: &Assistant, wait: Option<Duration>) -> Option<Arc<yoru_core::connectors::Connectors>> {
    let dir = assistant::default_dir()?;
    let connectors = match yoru_core::connectors::Connectors::open(dir, |_| {}) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("connectors: {e}");
            return None;
        }
    };
    if let Some(wait) = wait {
        for c in connectors.list().iter().filter(|c| c.enabled) {
            connectors.wait_ready(&c.id, wait);
        }
    }
    assistant.set_external(Some(connectors.clone()));
    Some(connectors)
}

fn watchers_file() -> Option<std::path::PathBuf> {
    assistant::default_dir().map(|d| d.join("watchers.json"))
}

fn open_url(url: &str) {
    let program = if cfg!(target_os = "macos") { "open" } else if cfg!(windows) { "explorer" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(url).spawn();
}

fn inbox_command(args: &[String]) -> ExitCode {
    let assistant = open_assistant();
    let inbox = &assistant.inbox;
    let done = |ok: bool, what: &str| {
        if ok {
            ExitCode::SUCCESS
        } else {
            eprintln!("{what}");
            ExitCode::FAILURE
        }
    };
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            for n in inbox.list() {
                let mark = if n.read { " " } else { "*" };
                println!("{mark} {:<14} [{:<6}] {}: {}", n.id, n.urgency.name(), n.source, n.title);
                if !n.text.is_empty() {
                    println!("{:<26}{}", "", n.text);
                }
            }
            ExitCode::SUCCESS
        }
        ["read", id] => done(inbox.mark_read(id), "no unread notification with that id"),
        ["read"] => done(inbox.mark_all_read() || true, ""),
        ["dismiss", id] => done(inbox.dismiss(id), "no notification with that id"),
        ["clear"] => done(inbox.clear() || true, ""),
        _ => done(false, "usage: inbox [read [ID] | dismiss ID | clear]"),
    }
}

fn memory_command(args: &[String]) -> ExitCode {
    let assistant = open_assistant();
    let memory = &assistant.memory;
    let result = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            print!("{}", memory.text());
            return ExitCode::SUCCESS;
        }
        ["forget", ids @ ..] if !ids.is_empty() => match ids.iter().map(|i| assistant::memory::fact_id(i)).collect::<Option<Vec<i64>>>() {
            Some(ids) => memory.forget(&ids),
            None => Err("forget takes facts' ids, as f12".into()),
        },
        ["remember", section, rest @ ..] => memory.remember(&rest.join(" "), None, section, false, false, None),
        _ => Err("usage: memory [forget ID... | remember SECTION TEXT]".into()),
    };
    match result {
        Ok(m) => {
            println!("{m}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn watch_command(args: &[String]) -> ExitCode {
    let watchers = Watchers::open(watchers_file());
    let fail = |e: &str| {
        eprintln!("{e}");
        ExitCode::FAILURE
    };
    let new = |name: &str, minutes: &str, kind: WatchKind| -> Result<Watcher, String> {
        let every_min = minutes.parse().map_err(|_| format!("{minutes}: not a number of minutes"))?;
        Ok(Watcher { id: String::new(), name: name.into(), kind, every_min, enabled: true, instructions: String::new(), max_urgency: assistant::Urgency::High })
    };
    let result: Result<String, String> = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => {
            for e in watchers.list() {
                let what = match &e.watcher.kind {
                    WatchKind::Tool { tool, arguments } => format!("tool {tool} {arguments}"),
                    WatchKind::Task { task } => format!("task: {task}"),
                };
                let state = if e.watcher.enabled { "on " } else { "off" };
                println!("{state} {:<20} every {:>4} min  told {:>3}  {what}", e.watcher.id, e.watcher.every_min, e.state.told);
                if let Some(err) = &e.state.last_error {
                    println!("{:<30}last error: {err}", "");
                }
            }
            return ExitCode::SUCCESS;
        }
        ["add-task", name, minutes, task @ ..] if !task.is_empty() => {
            new(name, minutes, WatchKind::Task { task: task.join(" ") }).and_then(|w| watchers.put(w)).map(|()| "added".into())
        }
        ["add-tool", name, minutes, tool, rest @ ..] => {
            let arguments = if rest.is_empty() { Ok(json!({})) } else { serde_json::from_str(&rest.join(" ")).map_err(|e| e.to_string()) };
            arguments
                .and_then(|arguments| new(name, minutes, WatchKind::Tool { tool: tool.to_string(), arguments }))
                .and_then(|w| watchers.put(w))
                .map(|()| "added (it runs inside the app or a running yoru, which has the connectors)".into())
        }
        [on @ ("on" | "off"), id] => match watchers.list().into_iter().find(|e| e.watcher.id == *id) {
            Some(mut e) => {
                e.watcher.enabled = *on == "on";
                watchers.put(e.watcher).map(|()| "done".into())
            }
            None => Err(format!("no watcher {id}")),
        },
        ["remove", id] => if watchers.remove(id) { Ok("removed".into()) } else { Err(format!("no watcher {id}")) },
        ["run", id] => match watchers.list().into_iter().find(|e| e.watcher.id == *id) {
            Some(e) => {
                let assistant = open_assistant();
                let _connectors = start_connectors(&assistant, Some(Duration::from_secs(10)));
                watchers::run_one(&assistant, &watchers, &e.watcher, &TaskHost).map(|n| format!("{n} new notification(s)"))
            }
            None => Err(format!("no watcher {id}")),
        },
        _ => Err("usage: watch [add-task NAME MINUTES TASK | add-tool NAME MINUTES TOOL [JSON] | on|off|run|remove ID]".into()),
    };
    match result {
        Ok(m) => {
            println!("{m}");
            ExitCode::SUCCESS
        }
        Err(e) => fail(&e),
    }
}

fn recap() -> ExitCode {
    let assistant = open_assistant();
    let _connectors = start_connectors(&assistant, Some(Duration::from_secs(10)));
    let Some(task) = assistant.tasks.get(assistant::tasks::RECAP_ID) else {
        eprintln!("there is no morning recap: it was removed from the scheduled tasks");
        return ExitCode::FAILURE;
    };
    match assistant::tasks::run(&assistant, &task, &TaskHost) {
        Ok(reply) => {
            if let Some(n) = assistant.inbox.list().first() {
                println!("{}: {}\n{}", n.source, n.title, n.text);
            }
            eprintln!("{reply}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn settings_command(key: Option<&str>, value: Option<&str>) -> ExitCode {
    let assistant = open_assistant();
    let mut settings = serde_json::to_value(assistant.settings()).unwrap_or_default();
    let (Some(key), Some(value)) = (key, value) else {
        println!("{}", serde_json::to_string_pretty(&settings).unwrap_or_default());
        let s = assistant.settings();
        match s.brain() {
            Some(b) => eprintln!("thinking with {} ({}){}", b.name(), s.model_of(b), if b.has_key() { "" } else { ", which has no key yet" }),
            None => eprintln!("no brain: add a key with yoru cloud key groq or google (free), anthropic or openai, or use Ollama (yoru settings provider ollama)"),
        }
        return ExitCode::SUCCESS;
    };
    let catalog = match key {
        "groq_model" => Some(Brain::Groq),
        "openai_model" => Some(Brain::OpenAi),
        "google_model" => Some(Brain::Google),
        _ => None,
    };
    if let Some(brain) = catalog
        && !assistant::compat::models(brain).iter().any(|(id, _)| *id == value)
    {
        let known: Vec<&str> = assistant::compat::models(brain).into_iter().map(|(id, _)| id).collect();
        eprintln!("unknown {} model {value}: one of {}", brain.name(), known.join(", "));
        return ExitCode::FAILURE;
    }
    if key == "ollama_model" {
        match cloud::list_models(&cloud::OLLAMA) {
            Ok(models) if !models.iter().any(|m| m == value) => eprintln!("Ollama has no {value} yet: ollama pull {value}"),
            Err(e) => eprintln!("{e}"),
            Ok(_) => {}
        }
    }
    // `auto`: the brain that has a key, Claude first.
    let value: Value = if key == "provider" && value == "auto" { Value::Null } else { serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.into())) };
    let slot = if settings.get(key).is_some() { settings.get_mut(key) } else { settings["quiet_hours"].get_mut(key) };
    let Some(slot) = slot else {
        eprintln!("no setting {key}");
        return ExitCode::FAILURE;
    };
    *slot = value;
    match serde_json::from_value(settings).map_err(|e| e.to_string()).and_then(|s| assistant.set_settings(s).map_err(|e| e.to_string())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// `yoru ask --llm`: the local language model, with the board's tools only.
fn ask_local(text: &str, language: Option<&str>, port: Option<String>, args: &LlmArgs) -> ExitCode {
    let agent = match agent(args, true, false) {
        Ok(a) => a,
        Err(why) => {
            eprintln!("{why}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("loading {}", agent.llm().config().label());
    if let Err(e) = agent.llm().warm_up() {
        eprintln!("{e}");
        return ExitCode::FAILURE;
    }
    let language = language.unwrap_or_else(|| intents::guess_language(text));
    let result = agent.respond(text, language, &BoardTools { board: board(port), language: language.to_string() });
    agent.llm().shutdown();
    match result {
        Ok(turn) => {
            for a in &turn.actions {
                println!("{}({}) -> {}{}", a.tool, a.arguments, if a.ok { "" } else { "failed: " }, a.result);
            }
            println!("{}", turn.reply);
            eprintln!(
                "{} requests, {} ms{}",
                turn.rounds,
                turn.elapsed_ms,
                turn.first_action_ms.map(|ms| format!(", first action after {ms} ms")).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// `--stt small` (a model from `yoru models`), `--stt parakeet` (on a Mac,
/// downloaded for the meetings) or `--stt path/to/ggml-model.bin`.
fn stt_config(model: &str, language: SttLanguage) -> Result<SttConfig, String> {
    if cloud::is_cloud_id(model) {
        return Ok(SttConfig { engine: SttEngine::Cloud(cloud::Client::new(model, Kind::Whisper)?), language });
    }
    if model == stt::PARAKEET {
        return Ok(SttConfig { engine: stt::parakeet()?, language });
    }
    let server = stt::find_server().ok_or("whisper-server not found: install whisper.cpp (brew install whisper-cpp)")?;
    let file = std::path::Path::new(model);
    let model = if file.is_file() {
        file.to_path_buf()
    } else {
        let known = Model::by_id(model).ok_or_else(|| format!("{model}: no such file, and not one of {}", model_ids()))?;
        if !known.is_installed() {
            return Err(format!("the {model} model isn't downloaded: yoru models download {model}"));
        }
        known.path().ok_or("no data folder for the models")?
    };
    Ok(SttConfig { engine: SttEngine::Local { server, model }, language })
}

/// `--tts`: the default voices, or those `--tts-voice` names.
fn tts_config(voices: &[String]) -> Result<TtsConfig, String> {
    let mut config = TtsConfig::with_default_voices();
    for id in voices {
        if let Some(r) = CloudRef::by_id(id).filter(|r| r.model.kind == Kind::Voice) {
            // One without a language (ElevenLabs') speaks both.
            for lang in r.model.language.map_or(vec!["it", "en"], |l| vec![l]) {
                config.voices.insert(lang.to_string(), id.clone());
            }
            continue;
        }
        let m = Model::by_id(id).filter(|m| m.kind == Kind::Voice).ok_or_else(|| format!("{id}: not a voice; see yoru models"))?;
        if !m.is_installed() {
            return Err(format!("the {id} voice isn't downloaded: yoru models download {id}"));
        }
        config.voices.insert(m.language.unwrap_or("en").to_string(), id.clone());
    }
    if config.voices.is_empty() {
        let defaults: Vec<&str> = ["it", "en"].into_iter().filter_map(models::default_voice).collect();
        return Err(format!("no voice downloaded: yoru models download {}", defaults.join(" (and) ")));
    }
    if let Some(e) = config.engines().find(|e| !config.pythons.contains_key(e)) {
        return Err(format!("{} isn't installed: yoru {} install", e.name(), e.key()));
    }
    TtsConfig::new(config.pythons, config.voices)
}

fn cloud_command(action: Option<CloudAction>) -> ExitCode {
    match action {
        None => {
            for p in cloud::PROVIDERS {
                let key = match p.key_source() {
                    Some((_, cloud::KeySource::Env)) => format!("key from {}", p.key_env),
                    Some((_, cloud::KeySource::Saved)) => "key saved".to_string(),
                    None => format!("no key: get one at {}, then yoru cloud key {}", p.keys_url, p.id),
                };
                println!("{:<8} {}. {key}", p.id, p.note);
                if let Some(place) = &p.place {
                    match p.place_source() {
                        Some((value, Some(cloud::KeySource::Env))) => println!("         {} {value} from {}", place.what, place.env),
                        Some((value, _)) => println!("         {} {value}", place.what),
                        None => println!("         no {}: yoru cloud place {} <{}>", place.what, p.id, place.what),
                    }
                }
                if p.api == cloud::Api::ElevenLabs {
                    // Its voices are the account's.
                    match p.api_key().map(|_| cloud::elevenlabs::voices()) {
                        Some(Ok(voices)) => voices.iter().for_each(|v| println!("         {}:voice/{}  {} ({})", p.id, v.voice_id, v.name, v.category)),
                        Some(Err(e)) => println!("         {e}"),
                        None => println!("         {}:voice/<voice_id>: the voices of your account", p.id),
                    }
                    continue;
                }
                let models: Vec<String> = p.models.iter().map(|m| format!("{}:{}", p.id, m.id)).collect();
                println!("         {}", models.join(", "));
            }
        }
        Some(CloudAction::Key { provider, forget }) => {
            let Some(p) = Provider::by_id(&provider) else {
                let ids: Vec<&str> = cloud::PROVIDERS.iter().map(|p| p.id).collect();
                eprintln!("unknown provider {provider:?}: {}", ids.join(", "));
                return ExitCode::FAILURE;
            };
            let key = if forget {
                None
            } else {
                eprintln!("{} API key ({}):", p.name, p.keys_url);
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).is_err() || line.trim().is_empty() {
                    eprintln!("no key read");
                    return ExitCode::FAILURE;
                }
                Some(line)
            };
            if let Err(e) = cloud::set_api_key(p, key.as_deref()) {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            if key.is_some() {
                // Something free of it: it only proves the key works.
                match p.check_key() {
                    Ok(()) => println!("{} key saved and working", p.name),
                    Err(e) => {
                        eprintln!("saved, but {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                println!("{} key forgotten", p.name);
            }
        }
        Some(CloudAction::Place { provider, place }) => {
            let Some(p) = Provider::by_id(&provider).filter(|p| p.place.is_some()) else {
                eprintln!("only bedrock and azure have a place, not {provider:?}");
                return ExitCode::FAILURE;
            };
            if let Err(e) = cloud::set_place(p, place.as_deref()) {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
            match p.check_key() {
                Ok(()) => println!("{} saved, and its key works there", p.name),
                Err(cloud::CloudError::NoKey { .. }) => println!("{} saved: now its key, yoru cloud key {}", p.name, p.id),
                Err(e) => {
                    eprintln!("saved, but {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    ExitCode::SUCCESS
}

fn engine_command(engine: tts::Engine, action: Option<EngineAction>) -> ExitCode {
    let name = engine.name();
    match action {
        None => match engine.python() {
            Some(python) => println!("{name} installed: {}", python.display()),
            None => {
                println!("{name} isn't installed: yoru {} install", engine.key());
                return ExitCode::FAILURE;
            }
        },
        Some(EngineAction::Install { python }) => {
            let Some(python) = python.or_else(|| tts::system_python(engine)) else {
                eprintln!("no Python 3.9 or later on the PATH: install one, or pass --python");
                return ExitCode::FAILURE;
            };
            eprintln!("installing {} with {}", engine.requirement(), python.display());
            match tts::install(engine, &python, |line| eprintln!("  {line}")) {
                Ok(p) => println!("{}", p.display()),
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    ExitCode::SUCCESS
}

fn model_ids() -> String {
    models::MODELS.iter().map(|m| m.id).collect::<Vec<_>>().join(", ")
}

fn models_command(action: Option<ModelsAction>) -> ExitCode {
    let find = |id: &str| Model::by_id(id).ok_or_else(|| format!("unknown model {id:?}: {}", model_ids()));
    let result = match action {
        None => {
            let hw = Hardware::detect();
            let rec = hardware::recommend(&hw);
            println!("This computer: {}\n  {}\n", hw.summary(), rec.why);
            let kinds = [(Kind::Whisper, "Speech-to-text (Whisper, --stt)"), (Kind::Voice, "Voices (Piper, --tts)"), (Kind::Llm, "Language models (llama.cpp, --llm)")];
            for (kind, title) in kinds {
                println!("{title}");
                for m in Model::of_kind(kind) {
                    let mark = if m.is_installed() { "installed" } else { "" };
                    let default = m.id == models::DEFAULT_MODEL || m.id == models::DEFAULT_LLM || m.language.and_then(models::default_voice) == Some(m.id);
                    let recommended = m.id == rec.whisper || Some(m.id) == rec.llm;
                    let tag = match (default, recommended) {
                        (true, true) => " (default, recommended here)",
                        (false, true) => " (recommended here)",
                        (true, false) => " (default)",
                        (false, false) => "",
                    };
                    println!("  {:<22} {:>5} MB  {:<9}  {}{tag}", m.id, m.bytes() / 1_000_000, mark, m.note);
                    if kind != Kind::Whisper {
                        println!("  {:<22}                     license: {}", "", m.license);
                    }
                }
                for r in CloudRef::of_kind(kind) {
                    let key = if r.provider.api_key().is_some() { "key set" } else { "no key" };
                    println!("  {:<22} cloud     {key:<9}  {}", r.id(), r.model.note);
                }
            }
            if let Some(dir) = stt::models_dir() {
                println!("\nin {}", dir.display());
            }
            Ok(())
        }
        Some(ModelsAction::Download { id }) => find(&id).and_then(|m| {
            let mut last = -1i32;
            let path = m
                .download(&AtomicBool::new(false), |p| {
                    let p = p.unwrap_or(0.0) as i32;
                    if p / 10 != last / 10 {
                        last = p;
                        eprint!("\r{} {p:>3} %", m.id);
                    }
                })
                .map_err(|e| format!("\n{}: {e}", m.id))?;
            eprintln!();
            println!("{}", path.display());
            Ok(())
        }),
        Some(ModelsAction::Remove { id }) => find(&id).and_then(|m| m.remove().map_err(|e| e.to_string())),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    }
}

fn wifi_command(port: Option<String>, action: Option<WifiAction>) -> ExitCode {
    let board = board(port);
    let wifi_call = |method: &str, params: Value, timeout: Duration| {
        board.session(|call| call(method, params.clone(), timeout)).map_err(|e| match e {
            yoru_core::CallError::Rpc { code: -32001, .. } => "that takes USB: plug the board in, and stream over USB meanwhile".to_string(),
            yoru_core::CallError::Rpc { code: -32601, .. } => "the board's firmware has no WiFi: update it to 1.4.3 or newer".to_string(),
            other => other.to_string(),
        })
    };
    let wait = Duration::from_secs(3);
    let keep = |reply: &Value, ssid: Option<&str>| -> Result<(), String> {
        match (reply["id"].as_str(), reply["key"].as_str()) {
            (Some(id), Some(key)) => {
                let kind = board.kind().map_err(|e| format!("couldn't tell which board this is: {e}"))?;
                wifi::remember(id, key, ssid.or(reply["ssid"].as_str()), kind).map_err(|e| format!("couldn't keep the pairing key: {e}"))
            }
            _ => Ok(()),
        }
    };
    let result = match action {
        None => wifi_call("wifi/status", serde_json::json!({}), wait).map(|status| {
            print_wifi(&status);
            let paired = wifi::load_paired();
            let here = status["id"].as_str().is_some_and(|id| paired.iter().any(|p| p.id == id));
            println!("this computer: {}", if here { "paired" } else { "not paired (yoru wifi pair, over USB)" });
        }),
        Some(WifiAction::Scan) => wifi_call("wifi/scan", serde_json::json!({}), yoru_core::hub::SCAN_TIMEOUT).map(|r| {
            for n in r["networks"].as_array().into_iter().flatten() {
                let lock = if n["secure"].as_bool() == Some(false) { "open" } else { "" };
                println!("{:>4} dBm  {} {lock}", n["rssi"], n["ssid"].as_str().unwrap_or(""));
            }
        }),
        Some(WifiAction::Set { ssid }) => {
            eprint!("Password for \"{ssid}\" (empty for an open network): ");
            let mut password = String::new();
            let _ = std::io::stdin().read_line(&mut password);
            let password = password.trim_end_matches(['\r', '\n']).to_string();
            wifi_call("wifi/set", serde_json::json!({"ssid": ssid, "password": password}), wait).and_then(|reply| {
                keep(&reply, Some(&ssid))?;
                // Joining takes a few seconds: say how it went.
                let deadline = std::time::Instant::now() + Duration::from_secs(20);
                let mut status = reply;
                while status["state"] == "connecting" && std::time::Instant::now() < deadline {
                    thread::sleep(Duration::from_secs(1));
                    status = wifi_call("wifi/status", serde_json::json!({}), wait)?;
                }
                print_wifi(&status);
                Ok(())
            })
        }
        Some(WifiAction::On | WifiAction::Off) => {
            let on = matches!(action, Some(WifiAction::On));
            wifi_call("wifi/set", serde_json::json!({"enabled": on}), wait).and_then(|reply| {
                keep(&reply, None)?;
                print_wifi(&reply);
                Ok(())
            })
        }
        Some(WifiAction::Pair) => wifi_call("wifi/pair", serde_json::json!({}), wait).and_then(|reply| {
            let ssid = wifi_call("wifi/status", serde_json::json!({}), wait).ok().and_then(|s| s["ssid"].as_str().map(str::to_string));
            keep(&reply, ssid.as_deref())?;
            println!("paired with board {}", reply["id"].as_str().unwrap_or("?"));
            Ok(())
        }),
        Some(WifiAction::Forget) => wifi_call("wifi/forget", serde_json::json!({}), wait).and_then(|reply| {
            if let Some(id) = reply["id"].as_str() {
                wifi::forget(id).map_err(|e| e.to_string())?;
            }
            println!("the board forgot its network");
            Ok(())
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn print_wifi(status: &Value) {
    let ssid = status["ssid"].as_str().unwrap_or("-");
    let state = status["state"].as_str().unwrap_or("?");
    print!("wifi: {state}, network {ssid}");
    if let Some(ip) = status["ip"].as_str() {
        print!(", {ip} ({}:{})", status["host"].as_str().unwrap_or(""), status["port"]);
    }
    if let Some(rssi) = status["rssi"].as_i64() {
        print!(", {rssi} dBm");
    }
    println!();
}

fn board(port: Option<String>) -> Board {
    Board::new(port, &format!("yoru-cli/{}", env!("CARGO_PKG_VERSION"))).on(BOARD.get().cloned().flatten())
}

fn boards(port: Option<String>, json: bool) -> ExitCode {
    match Board::new(port, &format!("yoru-cli/{}", env!("CARGO_PKG_VERSION"))).boards() {
        Ok(boards) if json => println!("{}", serde_json::to_string_pretty(&boards).unwrap()),
        Ok(boards) => {
            for b in boards {
                let id = b.id.as_deref().unwrap_or("(no id)");
                println!("{id}  {}  firmware {}  {}{}", b.kind.profile().slug, b.firmware, b.port, if b.primary { "  (primary)" } else { "" });
            }
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// `[a1b2c3d4e5f6] ` before a session's lines once a second board has been
/// seen, so a single board's output stays as it was.
fn board_tag(seen: &Mutex<HashSet<String>>, event: &ManagerEvent) -> String {
    let mut seen = seen.lock().unwrap();
    if let Some(target) = &event.target {
        seen.insert(target.clone());
    }
    match event.board.as_ref().or(event.target.as_ref()) {
        Some(name) if seen.len() > 1 => format!("[{name}] "),
        _ => String::new(),
    }
}

fn tools(port: Option<String>, json: bool) -> ExitCode {
    let result = board(port).list_tools().map_err(|e| e.to_string());
    match result {
        Ok(tools) if json => println!("{}", serde_json::to_string_pretty(&serde_json::json!({"tools": tools})).unwrap()),
        Ok(tools) => {
            for tool in tools {
                println!("{}  {}", tool.name, tool.description);
                let props = tool.input_schema.get("properties").and_then(Value::as_object);
                let required: Vec<&str> = tool.input_schema.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
                for (name, schema) in props.into_iter().flatten() {
                    println!("    --{name} {}{}", arg_hint(schema), if required.contains(&name.as_str()) { "  (required)" } else { "" });
                }
            }
        }
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// `<classic|rings|…>` or `<integer>` from a property's JSON schema.
fn arg_hint(schema: &Value) -> String {
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let names: Vec<String> = values.iter().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)).collect();
        return format!("<{}>", names.join("|"));
    }
    format!("<{}>", schema.get("type").and_then(Value::as_str).unwrap_or("value"))
}

fn call(port: Option<String>, json: bool, tool: &str, raw: &[String]) -> ExitCode {
    let arguments = match parse_tool_args(raw) {
        Ok(args) => args,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let result = board(port).call_tool(tool, arguments).map_err(|e| e.to_string());
    match result {
        Ok(result) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&result).unwrap());
            } else if let Some(structured) = &result.structured_content {
                println!("{}", serde_json::to_string_pretty(structured).unwrap());
            } else {
                println!("{}", result.text());
            }
            if result.is_error { ExitCode::FAILURE } else { ExitCode::SUCCESS }
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// One JSON object, or `--name value` pairs.
fn parse_tool_args(raw: &[String]) -> Result<Value, String> {
    if let [only] = raw
        && only.trim_start().starts_with('{')
    {
        return serde_json::from_str(only).map_err(|e| format!("arguments are not valid JSON: {e}"));
    }
    let mut args = Map::new();
    let mut it = raw.iter();
    while let Some(key) = it.next() {
        let name = key.strip_prefix("--").ok_or_else(|| format!("expected --name before `{key}`"))?;
        let (name, value) = match name.split_once('=') {
            Some((n, v)) => (n, v.to_string()),
            None => (name, it.next().ok_or_else(|| format!("--{name} needs a value"))?.clone()),
        };
        let value = serde_json::from_str(&value).unwrap_or(Value::String(value));
        args.insert(name.replace('-', "_"), value);
    }
    Ok(Value::Object(args))
}

fn summary(s: &Snapshot) -> String {
    format!("snapshot {}", s.ts)
}

fn permission_hint(port: &str) -> String {
    if cfg!(target_os = "linux") {
        format!(
            "The serial port is not writable. Add this user to dialout, then log out and back in:\n  \
             sudo usermod -aG dialout \"$USER\"\nUntil then: sudo chmod a+rw {port}"
        )
    } else {
        "The serial port is busy or not accessible; close idf.py monitor or other serial tools.".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn args(list: &[&str]) -> Result<Value, String> {
        parse_tool_args(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn tool_args_from_flags_or_json() {
        assert_eq!(args(&["--screen", "left", "--face", "rings"]), Ok(json!({"screen": "left", "face": "rings"})));
        assert_eq!(args(&["--percent=40"]), Ok(json!({"percent": 40})));
        assert_eq!(args(&["--text", "Ciao Duo"]), Ok(json!({"text": "Ciao Duo"})));
        assert_eq!(args(&[r#"{"degrees":180}"#]), Ok(json!({"degrees": 180})));
        assert_eq!(args(&[]), Ok(json!({})));
        assert!(args(&["--face"]).is_err());
        assert!(args(&["rings"]).is_err());
    }
}

