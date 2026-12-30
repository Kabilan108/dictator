/*
Copyright © 2025 kabilan108 tonykabilanokeke@gmail.com
*/

use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;

use dictator::ipc::{self, Client};
use dictator::utils::{self, exit_if_error};
use dictator::{daemon, glossary, storage};

const VERSION: &str = match option_env!("DICTATOR_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};

/// dictator is a voice typing daemon for linux that enables voice typing.
///
/// start the daemon with 'dictator daemon' then use commands like 'start', 'stop',
/// 'toggle', 'cancel', and 'status' to control voice recording and transcription.
#[derive(Parser)]
#[command(
    name = "dictator",
    about = "whisper typing daemon for linux",
    long_about,
    disable_version_flag = true
)]
struct Cli {
    /// log level (DEBUG, INFO, WARN, ERROR)
    #[arg(long, global = true, default_value = "INFO")]
    log_level: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// run the dictator daemon
    ///
    /// starts the dictator daemon in the foreground, listening for voice commands via ipc
    Daemon,
    /// start voice recording
    ///
    /// tells the daemon to start recording voice input
    Start,
    /// stop voice recording and transcribe
    ///
    /// tells the daemon to stop recording and start transcription
    Stop,
    /// toggle voice recording
    ///
    /// toggles between starting and stopping voice recording
    Toggle,
    /// cancel current operation
    ///
    /// cancels any current recording or transcription operation
    Cancel,
    /// get daemon status
    ///
    /// shows the current status of the dictator daemon
    Status,
    /// control the warm microphone
    ///
    /// the daemon keeps the selected microphone open while the session is
    /// unlocked, so a recording includes the moment before the start command.
    /// call 'release' before locking the screen and 'resume' after unlocking.
    Mic {
        #[command(subcommand)]
        action: MicAction,
    },
    /// retry a failed transcription
    ///
    /// retries the newest failed transcription, or a specific WAV recording
    Retry {
        /// WAV recording to transcribe (defaults to the newest failed recording)
        audio_file: Option<PathBuf>,
    },
    /// list or switch transcription providers
    ///
    /// providers are defined in config.json, whose active_provider is the
    /// default. 'use' switches the daemon to another configured provider for
    /// the next transcription; the choice is saved in runtime.json and kept
    /// across restarts. using the default again removes the override.
    Provider {
        #[command(subcommand)]
        action: Option<ProviderAction>,
    },
    /// print the version number
    ///
    /// prints the version number of the dictator daemon
    Version,
    /// initialize the dictator config
    ///
    /// initializes the dictator config with default values
    Init,
    /// list recent transcripts
    ///
    /// lists out the N most recent transcripts, where N is set based on the -n flag. default value is 10.
    Transcripts {
        /// number of recent transcripts to list (set to -1 for all)
        #[arg(
            short = 'n',
            long = "num",
            default_value_t = 10,
            allow_hyphen_values = true
        )]
        num: i64,
        /// print only the text of the transcripts
        #[arg(short = 't', long = "text")]
        text: bool,
    },
    /// record and annotate the screen
    ///
    /// runs 'dictator-capture' with the same arguments; see
    /// 'dictator capture --help'.
    #[command(disable_help_flag = true)]
    Capture {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// edit the vocabulary glossary
    ///
    /// terms in the glossary are sent with every transcription request to
    /// providers that set send_vocabulary, so the server spells them right.
    /// spoken aliases are local. changes apply to the next recording or retry.
    Glossary {
        #[command(subcommand)]
        action: GlossaryAction,
    },
    /// Generate the autocompletion script for the specified shell
    Completion {
        #[arg(value_enum)]
        shell: Shell,
    },
}

#[derive(Subcommand)]
enum GlossaryAction {
    /// print the terms, one per line
    List {
        /// include accepted spoken aliases below each preferred spelling
        #[arg(long)]
        aliases: bool,
    },
    /// add a term (quote terms that contain spaces)
    Add { term: String },
    /// remove a term, ignoring case
    Remove { term: String },
    /// replace a term in place, keeping its position
    Rename { from: String, to: String },
    /// replace this spoken phrase with the preferred spelling locally
    AddAlias { term: String, alias: String },
    /// stop replacing a spoken phrase
    RemoveAlias { term: String, alias: String },
}

#[derive(Subcommand)]
enum ProviderAction {
    /// print the configured providers (the default action)
    List,
    /// switch the daemon to a configured provider
    Use { name: String },
    /// send a provider (the active one by default) a request with its key
    /// and no audio, to see whether the key and endpoint work
    Check { name: Option<String> },
}

#[derive(Subcommand)]
enum MicAction {
    /// close the warm microphone until 'resume'; a recording in progress keeps capturing
    Release,
    /// reopen the warm microphone
    Resume,
}

async fn run_command(action: &str, success_msg: &str) {
    run_command_with_args(action, &[], success_msg).await;
}

async fn run_command_with_args(action: &str, args: &[String], success_msg: &str) {
    let client = Client::new();
    let response = exit_if_error(
        client
            .send_command(action, args)
            .await
            .map_err(daemon::not_running),
        1,
    );

    if response.success {
        println!("{success_msg}");
    } else {
        eprintln!("{action} command failed: {}", response.error);
        std::process::exit(1);
    }
}

async fn run_status() {
    let client = Client::new();
    let response = exit_if_error(client.status().await.map_err(daemon::not_running), 1);

    if response.success {
        let get = |key: &str| response.data.get(key).cloned().unwrap_or_default();
        println!("daemon status:");
        println!("  state:  {}", get(ipc::DATA_KEY_STATE));
        println!("  uptime: {}", get(ipc::DATA_KEY_UPTIME));
        if let Some(duration) = response.data.get(ipc::DATA_KEY_RECORDING_DURATION) {
            println!("  recording duration: {duration}");
        }
        if let Some(last_error) = response.data.get(ipc::DATA_KEY_LAST_ERROR) {
            println!("  last error: {last_error}");
        }
        if let Some(microphone) = response.data.get(ipc::DATA_KEY_MICROPHONE) {
            println!("  microphone: {microphone}");
        }
        if let Some(provider) = response.data.get(ipc::DATA_KEY_PROVIDER) {
            println!("  provider: {provider}");
        }
    } else {
        eprintln!("status command failed: {}", response.error);
        std::process::exit(1);
    }
}

/// One line per provider: `*` marks the active one, and the default and any
/// reason a provider cannot be used follow the endpoint.
fn format_providers(providers: &[ipc::ProviderSummary]) -> String {
    let name_width = providers.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let model_width = providers.iter().map(|p| p.model.len()).max().unwrap_or(0);
    let mut out = String::new();
    for provider in providers {
        let marker = if provider.active { '*' } else { ' ' };
        let mut line = format!(
            "{marker} {:<name_width$}  {:<model_width$}  {}",
            provider.name, provider.model, provider.endpoint
        );
        if provider.is_default {
            line.push_str("  [default]");
        }
        if !provider.usable {
            line.push_str(&format!("  [unusable: {}]", provider.problem));
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

async fn run_provider(action: Option<ProviderAction>) {
    let (args, verb) = match action.unwrap_or(ProviderAction::List) {
        ProviderAction::List => (None, "provider list"),
        ProviderAction::Use { name } => (Some(name), "provider use"),
        ProviderAction::Check { name } => return run_provider_check(name.as_deref()).await,
    };
    let action = if args.is_some() {
        ipc::ACTION_USE_PROVIDER
    } else {
        ipc::ACTION_PROVIDERS
    };
    let response = exit_if_error(
        Client::new()
            .send_command(action, &args.iter().cloned().collect::<Vec<_>>())
            .await
            .map_err(daemon::not_running),
        1,
    );
    let providers = match ipc::decode_providers(&response) {
        Ok(providers) => providers,
        Err(err) => {
            eprintln!("{verb} failed: {err:#}");
            std::process::exit(1);
        }
    };
    if args.is_none() {
        print!("{}", format_providers(&providers));
        return;
    }
    match providers.iter().find(|provider| provider.active) {
        Some(active) if active.is_default => {
            println!("using {} (the config default)", active.name)
        }
        Some(active) => println!("using {} for the next transcription", active.name),
        None => println!("provider updated"),
    }
}

async fn run_provider_check(name: Option<&str>) {
    let check = match Client::new().check_provider(name).await {
        Ok(check) => check,
        Err(err) => {
            eprintln!("provider check failed: {err:#}");
            std::process::exit(1);
        }
    };
    println!("{}", format_provider_check(&check));
    if check.outcome != ipc::CheckOutcome::Ready {
        std::process::exit(1);
    }
}

fn format_provider_check(check: &ipc::ProviderCheck) -> String {
    let verdict = match check.outcome {
        ipc::CheckOutcome::Ready => "ready",
        ipc::CheckOutcome::KeyRejected => "key rejected",
        ipc::CheckOutcome::Unreachable => "unreachable",
        ipc::CheckOutcome::Failed => "error",
        ipc::CheckOutcome::Unusable => "not usable",
        ipc::CheckOutcome::Reachable => "reachable",
    };
    let mut line = format!("{}: {verdict}", check.provider);
    if let Some(status) = check.status {
        line.push_str(&format!(" (HTTP {status}, {} ms)", check.latency_ms));
    }
    if !check.message.is_empty() {
        line.push_str(&format!(": {}", check.message));
    }
    line
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CreateOutcome {
    Created,
    AlreadyExists,
}

struct TempPath(PathBuf);

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn atomic_create_file_with(
    path: &Path,
    writer: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<CreateOutcome> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    match std::fs::symlink_metadata(path) {
        Ok(_) => return Ok(CreateOutcome::AlreadyExists),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    let temp_path = parent.join(format!(".config.json.{}.tmp", uuid::Uuid::new_v4()));
    let mut temp = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp_path)?;
    let cleanup = TempPath(temp_path.clone());

    writer(&mut temp)?;
    temp.sync_all()?;
    drop(temp);

    let outcome = match std::fs::hard_link(&temp_path, path) {
        Ok(()) => CreateOutcome::Created,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => CreateOutcome::AlreadyExists,
        Err(err) => return Err(err),
    };
    drop(cleanup);
    Ok(outcome)
}

fn initialize_config(config_dir: &Path, data: &[u8]) -> io::Result<CreateOutcome> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700).create(config_dir)?;

    atomic_create_file_with(&config_dir.join("config.json"), |file| file.write_all(data))
}

fn run_init() {
    let config_dir = &*utils::CONFIG_DIR;
    let config_path = config_dir.join("config.json");
    let data = match serde_json::to_vec_pretty(&utils::default_config()) {
        Ok(data) => data,
        Err(err) => {
            eprintln!("failed to serialize default config: {err}");
            std::process::exit(1);
        }
    };

    match initialize_config(config_dir, &data) {
        Ok(CreateOutcome::Created) => {
            eprintln!("Config written to {}", config_path.display());
            eprintln!(
                "Update api.providers.openai.key with your API key, then run 'dictator daemon'."
            );
        }
        Ok(CreateOutcome::AlreadyExists) => {
            eprintln!("Config already exists at {}", config_path.display());
        }
        Err(err) => {
            eprintln!("failed to write config file: {err}");
            std::process::exit(1);
        }
    }
}

fn run_transcripts(num: i64, text_only: bool) {
    if num <= 0 && num != -1 {
        eprintln!("invalid value for -n: must be > 0 or -1");
        std::process::exit(1);
    }

    let db = match storage::Db::new() {
        Ok(db) => db,
        Err(err) => {
            eprintln!("failed to open database: {err:#}");
            std::process::exit(1);
        }
    };

    let transcripts = match db.get_transcripts(num) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("failed to get transcripts: {err:#}");
            std::process::exit(1);
        }
    };

    if text_only {
        for t in &transcripts {
            println!("{}", t.text);
        }
    } else {
        match serde_json::to_string_pretty(&transcripts) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("failed to marshal JSON: {err}");
                std::process::exit(1);
            }
        }
    }
}

fn run_glossary(action: GlossaryAction) {
    let path = glossary::glossary_path();
    let result = match action {
        GlossaryAction::List { aliases } => {
            match exit_if_error(glossary::load_entries(&path), 1) {
                None => eprintln!(
                    "no glossary at {}; the server uses its default list",
                    path.display()
                ),
                Some(terms) if terms.is_empty() => {
                    eprintln!("the glossary is empty, so boosting is off")
                }
                Some(entries) => {
                    for entry in entries {
                        println!("{}", entry.term);
                        if aliases {
                            for alias in entry.aliases {
                                println!("  {alias}");
                            }
                        }
                    }
                }
            }
            return;
        }
        GlossaryAction::Add { term } => glossary::add(&path, &term)
            .map(|terms| format!("added; {} of {} terms", terms.len(), glossary::MAX_TERMS)),
        GlossaryAction::Rename { from, to } => glossary::rename(&path, &from, &to)
            .map(|terms| format!("renamed; {} of {} terms", terms.len(), glossary::MAX_TERMS)),
        GlossaryAction::AddAlias { term, alias } => {
            glossary::add_alias(&path, &term, &alias).map(|_| "added alias".to_owned())
        }
        GlossaryAction::RemoveAlias { term, alias } => {
            glossary::remove_alias(&path, &term, &alias).map(|_| "removed alias".to_owned())
        }
        GlossaryAction::Remove { term } => glossary::remove(&path, &term).map(|terms| {
            if terms.is_empty() {
                "removed; the glossary is now empty, so boosting is off".to_string()
            } else {
                format!("removed; {} of {} terms", terms.len(), glossary::MAX_TERMS)
            }
        }),
    };
    println!("{}", exit_if_error(result, 1));
}

async fn run_daemon() {
    exit_if_error(utils::ensure_directories(), 1);
    let cfg = exit_if_error(utils::get_config(), 1);
    let d = exit_if_error(daemon::Daemon::new(cfg).await, 1);
    exit_if_error(d.run().await, 1);
}

const CAPTURE_PROGRAM: &str = "dictator-capture";

/// Replaces this process with the capture program, which is a separate one
/// so that dictation needs neither FFmpeg nor Wayland. Returns why it could
/// not.
fn exec_capture(args: impl IntoIterator<Item = std::ffi::OsString>) -> io::Error {
    use std::os::unix::process::CommandExt;

    let beside = std::env::current_exe()
        .ok()
        .map(|program| program.with_file_name(CAPTURE_PROGRAM))
        .filter(|program| program.is_file());
    std::process::Command::new(beside.unwrap_or_else(|| CAPTURE_PROGRAM.into()))
        .args(args)
        .exec()
}

fn run_capture(args: impl IntoIterator<Item = std::ffi::OsString>) -> ! {
    let error = exec_capture(args);
    if error.kind() == io::ErrorKind::NotFound {
        eprintln!(
            "{CAPTURE_PROGRAM} is not installed; it comes with the desktop app's package, or \
             services.dictator.capture.enable in Home Manager"
        );
    } else {
        eprintln!("failed to run {CAPTURE_PROGRAM}: {error}");
    }
    std::process::exit(1);
}

fn main() {
    // Before clap, which would take options such as --log-level for its own.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|command| command == "capture") {
        run_capture(args);
    }
    let cli = Cli::parse();
    utils::setup_logger(&cli.log_level);

    let daemon_runtime = matches!(&cli.command, Commands::Daemon);
    match cli.command {
        Commands::Version => println!("{VERSION}"),
        Commands::Init => run_init(),
        Commands::Transcripts { num, text } => run_transcripts(num, text),
        Commands::Glossary { action } => run_glossary(action),
        Commands::Capture { args } => run_capture(args),
        Commands::Completion { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "dictator", &mut std::io::stdout());
        }
        command => run_async(command, daemon_runtime),
    }
}

fn run_async(command: Commands, daemon_runtime: bool) {
    let runtime = if daemon_runtime {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    };
    let runtime = exit_if_error(runtime.map_err(anyhow::Error::from), 1);

    runtime.block_on(async move {
        match command {
            Commands::Daemon => run_daemon().await,
            Commands::Start => run_command(ipc::ACTION_START, "Recording started").await,
            Commands::Stop => {
                run_command(ipc::ACTION_STOP, "Recording stopped, transcribing").await
            }
            Commands::Toggle => run_command(ipc::ACTION_TOGGLE, "toggled daemon").await,
            Commands::Cancel => run_command(ipc::ACTION_CANCEL, "operation canceled").await,
            Commands::Status => run_status().await,
            Commands::Provider { action } => run_provider(action).await,
            Commands::Mic { action } => {
                let (arg, message) = match action {
                    MicAction::Release => (ipc::MIC_RELEASE, "microphone released"),
                    MicAction::Resume => (ipc::MIC_RESUME, "microphone resumed"),
                };
                run_command_with_args(ipc::ACTION_MIC, &[arg.to_owned()], message).await
            }
            Commands::Retry { audio_file } => match dictator::retry::run(audio_file).await {
                Ok(output) => {
                    let mut stdout = io::stdout().lock();
                    exit_if_error(
                        writeln!(stdout, "{}", output.text)
                            .and_then(|()| stdout.flush())
                            .map_err(anyhow::Error::from),
                        1,
                    );
                    if let Some(err) = output.save_error {
                        eprintln!("retry warning: {err:#}");
                        std::process::exit(1);
                    }
                }
                Err(err) => {
                    eprintln!("retry failed: {err:#}");
                    std::process::exit(1);
                }
            },
            Commands::Version
            | Commands::Init
            | Commands::Transcripts { .. }
            | Commands::Glossary { .. }
            | Commands::Capture { .. }
            | Commands::Completion { .. } => unreachable!("sync command routed to async runtime"),
        }
    });
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Barrier};

    use super::*;

    #[test]
    fn provider_list_marks_active_default_and_unusable_entries() {
        let entry =
            |name: &str, model: &str, active, is_default, problem: &str| ipc::ProviderSummary {
                name: name.into(),
                model: model.into(),
                endpoint: format!("https://{name}.test/v1"),
                usable: problem.is_empty(),
                problem: problem.into(),
                active,
                is_default,
                send_vocabulary: false,
            };
        let text = format_providers(&[
            entry(
                "groq",
                "whisper-large-v3",
                false,
                false,
                "GROQ_API_KEY is not set in the daemon's environment",
            ),
            entry("openai", "gpt-4o-transcribe", true, false, ""),
            entry("siren", "large-v3", false, true, ""),
        ]);
        let expected = [
            "  groq    whisper-large-v3   https://groq.test/v1  [unusable: GROQ_API_KEY is not set in the daemon's environment]",
            "* openai  gpt-4o-transcribe  https://openai.test/v1",
            "  siren   large-v3           https://siren.test/v1  [default]",
        ];
        assert_eq!(text.lines().collect::<Vec<_>>(), expected);
    }

    #[test]
    fn failed_write_never_publishes_partial_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let err = atomic_create_file_with(&path, |file| {
            file.write_all(b"partial")?;
            Err(io::Error::other("injected write failure"))
        })
        .unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn existing_config_is_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"keep me").unwrap();

        let outcome = initialize_config(dir.path(), b"replacement").unwrap();

        assert_eq!(outcome, CreateOutcome::AlreadyExists);
        assert_eq!(std::fs::read(path).unwrap(), b"keep me");
    }

    #[test]
    fn existing_config_does_not_change_directory_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        std::fs::create_dir(&config_dir).unwrap();
        std::fs::set_permissions(&config_dir, std::fs::Permissions::from_mode(0o750)).unwrap();
        std::fs::write(config_dir.join("config.json"), b"keep me").unwrap();

        let outcome = initialize_config(&config_dir, b"replacement").unwrap();

        assert_eq!(outcome, CreateOutcome::AlreadyExists);
        assert_eq!(
            std::fs::metadata(config_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn dangling_config_symlink_counts_as_existing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::os::unix::fs::symlink("missing-target", &path).unwrap();

        let outcome =
            atomic_create_file_with(&path, |file| file.write_all(b"replacement")).unwrap();

        assert_eq!(outcome, CreateOutcome::AlreadyExists);
        assert_eq!(
            std::fs::read_link(path).unwrap(),
            Path::new("missing-target")
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_initializers_publish_once_with_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let barrier = Arc::new(Barrier::new(8));
        let mut threads = Vec::new();

        for _ in 0..8 {
            let config_dir = config_dir.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                initialize_config(&config_dir, b"complete config").unwrap()
            }));
        }

        let outcomes: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == CreateOutcome::Created)
                .count(),
            1
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == CreateOutcome::AlreadyExists)
                .count(),
            7
        );

        let path = config_dir.join("config.json");
        assert_eq!(std::fs::read(&path).unwrap(), b"complete config");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::read_dir(config_dir).unwrap().count(), 1);
    }
}
