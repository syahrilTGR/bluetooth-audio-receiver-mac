mod launch_agent;
mod media;
mod runtime;
mod supervisor;
mod tray;

use std::io::{self, BufRead};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc, Mutex};
use std::thread;

use bt_core::types::BdAddr;
use supervisor::{DongleSupervisor, SupervisorCommand, UiSnapshot};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct CliArgs {
    wav_path: Option<PathBuf>,
    no_audio: bool,
    cli_mode: bool,
}

fn parse_args<I, S>(args: I) -> Result<CliArgs, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let mut wav_path = None;
    let mut no_audio = false;
    let mut cli_mode = false;

    while let Some(arg) = iter.next() {
        if arg == "--wav" {
            let path = iter
                .next()
                .ok_or_else(|| "missing path argument after --wav".to_owned())?;
            if path.is_empty() {
                return Err("WAV path after --wav must not be empty".to_owned());
            }
            if wav_path.is_some() {
                return Err("--wav specified more than once".to_owned());
            }
            wav_path = Some(PathBuf::from(path));
        } else if let Some(path) = arg.strip_prefix("--wav=") {
            if path.is_empty() {
                return Err("WAV path in --wav=<path> must not be empty".to_owned());
            }
            if wav_path.is_some() {
                return Err("--wav specified more than once".to_owned());
            }
            wav_path = Some(PathBuf::from(path));
        } else if arg == "--no-audio" {
            no_audio = true;
        } else if arg == "--cli" {
            cli_mode = true;
        } else {
            return Err(format!(
                "unknown argument: `{arg}` (supported: --wav <path>, --no-audio)"
            ));
        }
    }

    Ok(CliArgs {
        wav_path,
        no_audio,
        cli_mode,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliCommand {
    Pair,
    Cancel,
    Connect,
    Forget(Option<BdAddr>),
    WavStart(PathBuf),
    WavStop,
    AudioOn,
    AudioOff,
    Status,
    Help,
    Quit,
}

enum StdinEvent {
    Line(String),
    Eof,
}

fn parse_cli_command(line: &str) -> Result<Option<CliCommand>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut parts = trimmed.split_whitespace();
    let verb = parts.next().unwrap_or_default().to_ascii_lowercase();
    let arg = parts.next();
    let extra = parts.next();

    if extra.is_some() {
        return Err(format!(
            "too many arguments for `{verb}` (try `help` for usage)"
        ));
    }

    match verb.as_str() {
        "pair" if arg.is_none() => Ok(Some(CliCommand::Pair)),
        "cancel" if arg.is_none() => Ok(Some(CliCommand::Cancel)),
        "connect" if arg.is_none() => Ok(Some(CliCommand::Connect)),
        "status" if arg.is_none() => Ok(Some(CliCommand::Status)),
        "help" | "?" if arg.is_none() => Ok(Some(CliCommand::Help)),
        "quit" | "exit" if arg.is_none() => Ok(Some(CliCommand::Quit)),
        "forget" => match arg {
            None => Ok(Some(CliCommand::Forget(None))),
            Some(addr_str) => BdAddr::from_str_colon(addr_str)
                .map(|addr| Some(CliCommand::Forget(Some(addr))))
                .map_err(|err| format!("{err}")),
        },
        "wav" => match arg {
            None => Err("usage: wav <path> | wav stop".to_owned()),
            Some(s) if s.eq_ignore_ascii_case("stop") => Ok(Some(CliCommand::WavStop)),
            Some(path) => Ok(Some(CliCommand::WavStart(PathBuf::from(path)))),
        },
        "audio" => match arg {
            Some(s) if s.eq_ignore_ascii_case("on") => Ok(Some(CliCommand::AudioOn)),
            Some(s) if s.eq_ignore_ascii_case("off") => Ok(Some(CliCommand::AudioOff)),
            _ => Err("usage: audio on | audio off".to_owned()),
        },
        "pair" | "cancel" | "connect" | "status" | "help" | "?" | "quit" | "exit" => {
            Err(format!("command `{verb}` does not take arguments"))
        }
        _ => Err(format!(
            "unknown command: `{trimmed}` (try: pair, cancel, connect, forget [BD_ADDR], wav <path|stop>, audio <on|off>, status, help, quit)"
        )),
    }
}

fn spawn_stdin_reader() -> mpsc::Receiver<StdinEvent> {
    let (tx, rx) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("stdin-cli".into())
        .spawn(move || {
            let stdin = io::stdin();
            for line_res in stdin.lock().lines() {
                match line_res {
                    Ok(line) => {
                        if tx.send(StdinEvent::Line(line)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "stdin read error; closing CLI input");
                        break;
                    }
                }
            }
            let _ = tx.send(StdinEvent::Eof);
        });
    rx
}

fn log_help() {
    tracing::info!(
        "commands: pair | cancel | connect | forget [BD_ADDR] | wav <path|stop> | audio <on|off> | status | help | quit"
    );
}

fn run_cli(args: CliArgs) -> Result<(), String> {
    type LoggedKey = (String, Option<BdAddr>, bool, Option<u64>);
    let last_logged: Mutex<Option<LoggedKey>> = Mutex::new(None);
    let supervisor = DongleSupervisor::start(
        args.wav_path,
        !args.no_audio,
        move |snapshot: UiSnapshot| {
            let key = (
                format!("{:?}", snapshot.dongle),
                snapshot.connected_peer,
                snapshot.avdtp_streaming,
                snapshot.pairing_remaining_secs,
            );
            let mut guard = last_logged.lock().unwrap_or_else(|p| p.into_inner());
            if guard.as_ref() != Some(&key) {
                tracing::info!(
                    dongle = ?snapshot.dongle,
                    connected_peer = snapshot.connected_peer.map(|a| a.to_colon_string()).as_deref().unwrap_or("none"),
                    encrypted = snapshot.encrypted,
                    avdtp_streaming = snapshot.avdtp_streaming,
                    pairing_remaining_secs = snapshot.pairing_remaining_secs,
                    known_devices = snapshot.known_devices.len(),
                    can_connect_now = snapshot.can_connect_now,
                    audio_device = snapshot.audio_device.as_deref().unwrap_or("none"),
                    "supervisor status"
                );
                *guard = Some(key);
            }
        },
    )?;

    let stdin_rx = spawn_stdin_reader();
    log_help();

    loop {
        match stdin_rx.recv() {
            Ok(StdinEvent::Eof) => {
                tracing::info!("stdin EOF received; shutting down");
                break;
            }
            Ok(StdinEvent::Line(line)) => match parse_cli_command(&line) {
                Ok(None) => {}
                Ok(Some(CliCommand::Pair)) => supervisor.send(SupervisorCommand::StartPairing),
                Ok(Some(CliCommand::Cancel)) => supervisor.send(SupervisorCommand::CancelPairing),
                Ok(Some(CliCommand::Connect)) => supervisor.send(SupervisorCommand::ConnectNow),
                Ok(Some(CliCommand::Forget(requested))) => {
                    let target = match requested {
                        Some(addr) => Some(addr),
                        None => {
                            match runtime::load_store_snapshot(
                                true,
                                supervisor::DongleStatus::NotPlugged,
                            ) {
                                Ok(snapshot) => match snapshot.known_devices.as_slice() {
                                    [] => {
                                        tracing::info!("no paired devices to forget");
                                        None
                                    }
                                    [only] => Some(only.bd_addr),
                                    many => {
                                        let list = many
                                            .iter()
                                            .map(|d| d.bd_addr.to_colon_string())
                                            .collect::<Vec<_>>()
                                            .join(", ");
                                        tracing::info!(
                                            "multiple paired devices stored ({list}); specify `forget <BD_ADDR>`"
                                        );
                                        None
                                    }
                                },
                                Err(err) => {
                                    tracing::warn!(error = %err, "failed to load store for forget");
                                    None
                                }
                            }
                        }
                    };
                    if let Some(addr) = target {
                        supervisor.send(SupervisorCommand::ForgetDevice(addr));
                    }
                }
                Ok(Some(CliCommand::WavStart(path))) => {
                    supervisor.send(SupervisorCommand::SetWavPath(Some(path)));
                }
                Ok(Some(CliCommand::WavStop)) => {
                    supervisor.send(SupervisorCommand::SetWavPath(None));
                }
                Ok(Some(CliCommand::AudioOn)) => {
                    supervisor.send(SupervisorCommand::SetAudioEnabled(true));
                }
                Ok(Some(CliCommand::AudioOff)) => {
                    supervisor.send(SupervisorCommand::SetAudioEnabled(false));
                }
                Ok(Some(CliCommand::Status)) => {
                    supervisor.send(SupervisorCommand::RequestStatus);
                }
                Ok(Some(CliCommand::Help)) => log_help(),
                Ok(Some(CliCommand::Quit)) => {
                    tracing::info!("quit requested; shutting down");
                    break;
                }
                Err(msg) => tracing::warn!("{msg}"),
            },
            Err(_) => break,
        }
    }

    supervisor.shutdown();
    Ok(())
}

/// Single-instance guard: an atomic pidfile in Application Support. A second
/// copy (LaunchAgent + manual double-click, or `--cli` while the menu bar
/// app runs) is refused instead of fighting over the USB dongle. Stale locks
/// from dead processes are reclaimed.
struct InstanceLock {
    path: PathBuf,
}

impl InstanceLock {
    fn acquire(path: &std::path::Path) -> Result<Self, String> {
        use std::io::Write;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
        }
        for _ in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self {
                        path: path.to_path_buf(),
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder_pid = std::fs::read_to_string(path)
                        .ok()
                        .and_then(|raw| raw.trim().parse::<u32>().ok());
                    let holder_alive = holder_pid.is_some_and(|pid| {
                        std::process::Command::new("/bin/kill")
                            .args(["-0", &pid.to_string()])
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .is_ok_and(|status| status.success())
                    });
                    if holder_alive {
                        return Err(format!(
                            "BT Audio Receiver SYH sudah berjalan (pid {}); kopi kedua ditolak",
                            holder_pid.unwrap_or_default()
                        ));
                    }
                    // Stale lock: reclaim and retry once.
                    let _ = std::fs::remove_file(path);
                }
                Err(err) => {
                    return Err(format!(
                        "failed to create instance lock {}: {err}",
                        path.display()
                    ));
                }
            }
        }
        Err("failed to acquire instance lock".to_owned())
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if let Ok(raw) = std::fs::read_to_string(&self.path) {
            if raw.trim() == std::process::id().to_string() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

fn default_instance_lock_path() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| "HOME environment variable is not set".to_owned())?;
    Ok(home
        .join("Library/Application Support/local.syahril.bt-audio-receiver")
        .join("instance.lock"))
}

fn init_logging(cli_mode: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if cli_mode {
        tracing_subscriber::fmt().with_env_filter(filter).init();
        return;
    }
    // Menu bar mode: log to ~/Library/Logs/local.syahril.bt-audio-receiver.log
    // (append), falling back to stderr if the file cannot be opened.
    let log_file = launch_agent::default_log_path().and_then(|path| {
        // Bound log growth: rotate once past ~5 MB (single generation).
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() > 5_000_000 {
                let rotated = path.with_extension("log.1");
                let _ = std::fs::rename(&path, &rotated);
            }
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| format!("failed to open {}: {err}", path.display()))
    });
    match log_file {
        Ok(file) => {
            let file = std::sync::Mutex::new(file);
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(move || {
                    let guard = file.lock().unwrap_or_else(|p| p.into_inner());
                    guard.try_clone().expect("clone log file handle")
                })
                .init();
        }
        Err(err) => {
            tracing_subscriber::fmt().with_env_filter(filter).init();
            tracing::warn!(error = %err, "file logging unavailable; logging to stderr");
        }
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::FAILURE;
        }
    };
    init_logging(args.cli_mode);
    let _instance_lock =
        match default_instance_lock_path().and_then(|path| InstanceLock::acquire(&path)) {
            Ok(lock) => lock,
            Err(err) => {
                tracing::error!("{err}");
                return ExitCode::FAILURE;
            }
        };

    let result = if args.cli_mode {
        run_cli(args)
    } else {
        tray::run_menubar(args.wav_path, !args.no_audio)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDR_A: &str = "AA:BB:CC:DD:EE:01";

    #[test]
    fn parse_cli_command_supports_all_commands_and_rejects_bad_input() {
        assert_eq!(parse_cli_command("   \n"), Ok(None));
        assert_eq!(parse_cli_command("pair"), Ok(Some(CliCommand::Pair)));
        assert_eq!(parse_cli_command(" PAIR "), Ok(Some(CliCommand::Pair)));
        assert_eq!(parse_cli_command("cancel"), Ok(Some(CliCommand::Cancel)));
        assert_eq!(parse_cli_command("connect"), Ok(Some(CliCommand::Connect)));
        assert_eq!(
            parse_cli_command("forget"),
            Ok(Some(CliCommand::Forget(None)))
        );
        assert_eq!(
            parse_cli_command("forget aa:bb:cc:dd:ee:01"),
            Ok(Some(CliCommand::Forget(Some(
                BdAddr::from_str_colon(ADDR_A).unwrap()
            ))))
        );
        assert_eq!(parse_cli_command("status"), Ok(Some(CliCommand::Status)));
        assert_eq!(parse_cli_command("help"), Ok(Some(CliCommand::Help)));
        assert_eq!(parse_cli_command("?"), Ok(Some(CliCommand::Help)));
        assert_eq!(parse_cli_command("quit"), Ok(Some(CliCommand::Quit)));
        assert_eq!(parse_cli_command("exit"), Ok(Some(CliCommand::Quit)));

        assert!(parse_cli_command("pair extra").is_err());
        assert!(parse_cli_command("forget not-an-addr").is_err());
        assert!(parse_cli_command("forget AA:BB:CC:DD:EE:01 extra").is_err());
        assert!(parse_cli_command("bogus").is_err());
    }

    #[test]
    fn parse_args_supports_optional_wav_flag_and_cli_wav_commands() {
        assert_eq!(
            parse_args(std::iter::empty::<&str>()),
            Ok(CliArgs {
                wav_path: None,
                no_audio: false,
                cli_mode: false,
            })
        );
        assert_eq!(
            parse_args(["--wav", "out.wav"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("out.wav")),
                no_audio: false,
                cli_mode: false,
            })
        );
        assert_eq!(
            parse_args(["--wav=out.wav"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("out.wav")),
                no_audio: false,
                cli_mode: false,
            })
        );
        assert!(parse_args(["--wav"]).is_err());
        assert!(parse_args(["--wav="]).is_err());
        assert!(parse_args(["--wav", ""]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["positional"]).is_err());

        assert_eq!(
            parse_cli_command("wav rec.wav"),
            Ok(Some(CliCommand::WavStart(std::path::PathBuf::from(
                "rec.wav"
            ))))
        );
        assert_eq!(parse_cli_command("wav stop"), Ok(Some(CliCommand::WavStop)));
        assert_eq!(parse_cli_command("WAV STOP"), Ok(Some(CliCommand::WavStop)));
        assert!(parse_cli_command("wav").is_err());
        assert!(parse_cli_command("wav a b").is_err());
    }

    #[test]
    fn parse_args_supports_no_audio_and_wav_flags() {
        assert_eq!(
            parse_args(["--no-audio"]),
            Ok(CliArgs {
                wav_path: None,
                no_audio: true,
                cli_mode: false,
            })
        );
        assert_eq!(
            parse_args(["--wav", "foo.wav", "--no-audio"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("foo.wav")),
                no_audio: true,
                cli_mode: false,
            })
        );
        assert_eq!(
            parse_args(["--no-audio", "--wav=foo.wav"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("foo.wav")),
                no_audio: true,
                cli_mode: false,
            })
        );
        assert!(parse_args(["--no-audio=1"]).is_err());
    }

    #[test]
    fn parse_cli_command_supports_audio_on_and_off() {
        assert_eq!(parse_cli_command("audio on"), Ok(Some(CliCommand::AudioOn)));
        assert_eq!(
            parse_cli_command("AUDIO OFF"),
            Ok(Some(CliCommand::AudioOff))
        );
        assert!(parse_cli_command("audio").is_err());
        assert!(parse_cli_command("audio maybe").is_err());
        assert!(parse_cli_command("audio on extra").is_err());
    }

    #[test]
    fn parse_args_supports_cli_flag_alongside_wav_and_no_audio() {
        assert_eq!(
            parse_args(["--cli"]),
            Ok(CliArgs {
                wav_path: None,
                no_audio: false,
                cli_mode: true,
            })
        );
        assert_eq!(
            parse_args(["--cli", "--wav", "foo.wav", "--no-audio"]),
            Ok(CliArgs {
                wav_path: Some(std::path::PathBuf::from("foo.wav")),
                no_audio: true,
                cli_mode: true,
            })
        );
        assert!(!parse_args(std::iter::empty::<&str>()).unwrap().cli_mode);
        assert!(parse_args(["--cli=1"]).is_err());
    }

    #[test]
    fn instance_lock_blocks_second_holder_and_releases_on_drop() {
        let dir = std::env::temp_dir().join(format!(
            "bt-receiver-instance-lock-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("instance.lock");

        let first = InstanceLock::acquire(&path).expect("first acquire");
        assert!(
            InstanceLock::acquire(&path).is_err(),
            "second holder must be refused"
        );
        drop(first);
        let second = InstanceLock::acquire(&path).expect("acquire after release");
        drop(second);

        // Stale lock from a dead pid is reclaimed.
        std::fs::write(&path, "999999").unwrap();
        let third = InstanceLock::acquire(&path).expect("stale lock reclaimed");
        drop(third);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
