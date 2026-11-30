//! Standalone headless CLI host for Mergeon Remote Watch (`mergeon-watch`).

use std::fs;
use std::io::{self, BufRead, IsTerminal};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow, bail};
use mergeon_remote_host::{HostConfig, detect_tailscale_identity, start_host, validate_bind_addr};
use mergeon_remote_protocol::{DEFAULT_PORT, ExposureMode};
use uuid::Uuid;

const DEFAULT_PAIR_TTL_SECS: i64 = 600;
const DEFAULT_MAX_DEPTH: usize = 3;

#[derive(Debug)]
struct CliArgs {
    bind: Option<SocketAddr>,
    port: u16,
    tailscale_host: Option<String>,
    label: Option<String>,
    mode: String,
    roots: Vec<String>,
    max_depth: usize,
    state_dir: Option<PathBuf>,
    pair_ttl: i64,
    show_help: bool,
}

fn default_state_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library").join("Application Support"));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        });

    base.unwrap_or_else(|| PathBuf::from("."))
        .join("Mergeon")
        .join("remote-watch")
}

fn load_or_create_host_id(state_dir: &Path) -> Result<String> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join("host_id");
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let id = format!("host-{}", Uuid::new_v4());
    fs::write(&path, format!("{id}\n"))?;
    Ok(id)
}

fn parse_args() -> Result<CliArgs> {
    let mut args = CliArgs {
        bind: None,
        port: DEFAULT_PORT,
        tailscale_host: None,
        label: None,
        mode: "mergeon".to_string(),
        roots: Vec::new(),
        max_depth: DEFAULT_MAX_DEPTH,
        state_dir: None,
        pair_ttl: DEFAULT_PAIR_TTL_SECS,
        show_help: false,
    };

    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                args.show_help = true;
                return Ok(args);
            }
            "--bind" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--bind requires an <ip:port> value"))?;
                args.bind = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|e| anyhow!("Invalid --bind address '{value}': {e}"))?,
                );
            }
            "--port" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--port requires a numeric port"))?;
                args.port = value
                    .parse::<u16>()
                    .map_err(|e| anyhow!("Invalid --port '{value}': {e}"))?;
            }
            "--tailscale-host" => {
                let value = iter.next().ok_or_else(|| {
                    anyhow!("--tailscale-host requires a hostname or Tailscale IP")
                })?;
                args.tailscale_host = Some(value);
            }
            "--label" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--label requires a display name"))?;
                args.label = Some(value);
            }
            "--mode" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--mode requires one of: mergeon, roots, all"))?;
                args.mode = value;
            }
            "--root" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--root requires a directory path"))?;
                args.roots.push(value);
            }
            "--max-depth" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--max-depth requires a non-negative integer"))?;
                args.max_depth = value
                    .parse::<usize>()
                    .map_err(|e| anyhow!("Invalid --max-depth '{value}': {e}"))?;
            }
            "--state-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--state-dir requires a directory path"))?;
                args.state_dir = Some(PathBuf::from(value));
            }
            "--pair-ttl" => {
                let value = iter
                    .next()
                    .ok_or_else(|| anyhow!("--pair-ttl requires seconds"))?;
                args.pair_ttl = value
                    .parse::<i64>()
                    .map_err(|e| anyhow!("Invalid --pair-ttl '{value}': {e}"))?;
            }
            other => {
                bail!("Unknown argument '{other}'. Run with --help for usage.");
            }
        }
    }

    Ok(args)
}

fn print_help() {
    println!(
        "\
mergeon-watch — Read-only Tailscale Remote Watch host for Mergeon

USAGE:
  mergeon-watch [OPTIONS]

OPTIONS:
  --bind <ip:port>          Socket address to bind (defaults to Tailscale IPv4 or 127.0.0.1)
  --port <port>             TCP port when --bind is omitted (default: {DEFAULT_PORT})
  --tailscale-host <host>   MagicDNS name or Tailscale IP advertised in pairing URIs
  --label <name>            Human-friendly host label (defaults to Tailscale or system hostname)
  --mode <mode>             Exposure mode: mergeon | roots | all (default: mergeon)
  --root <path>             Root directory to scan in 'roots' mode (repeatable)
  --max-depth <n>           Maximum scan depth for 'roots' mode (default: {DEFAULT_MAX_DEPTH})
  --state-dir <path>        Directory for host_id and paired sessions.json
  --pair-ttl <secs>         Pairing code lifetime in seconds (default: {DEFAULT_PAIR_TTL_SECS})
  -h, --help                Show this help message"
    );
}

fn build_exposure_mode(args: &CliArgs) -> Result<ExposureMode> {
    match args.mode.to_ascii_lowercase().as_str() {
        "mergeon" => Ok(ExposureMode::MergeonList),
        "roots" => {
            if args.roots.is_empty() {
                bail!("--mode roots requires at least one --root <path>");
            }
            Ok(ExposureMode::RootDirectories {
                roots: args.roots.clone(),
                max_depth: args.max_depth,
            })
        }
        "all" => Ok(ExposureMode::BrowseAll),
        other => bail!("Invalid --mode '{other}' (expected mergeon, roots, or all)"),
    }
}

fn detect_system_hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Mergeon Host".to_string())
}

fn main() -> Result<()> {
    let args = parse_args()?;
    if args.show_help {
        print_help();
        return Ok(());
    }

    let exposure_mode = build_exposure_mode(&args)?;
    let ts = detect_tailscale_identity();

    let bind_addr = if let Some(addr) = args.bind {
        addr
    } else if let Some(ip_str) = ts.as_ref().and_then(|t| t.ipv4.as_deref()) {
        let ip: IpAddr = ip_str.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        SocketAddr::new(ip, args.port)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), args.port)
    };

    validate_bind_addr(bind_addr, false)?;

    let advertise_host = args
        .tailscale_host
        .clone()
        .or_else(|| ts.as_ref().and_then(|t| t.dns_name.clone()))
        .or_else(|| ts.as_ref().and_then(|t| t.ipv4.clone()))
        .unwrap_or_else(|| bind_addr.ip().to_string());

    let label = args
        .label
        .clone()
        .or_else(|| ts.as_ref().and_then(|t| t.host_name.clone()))
        .unwrap_or_else(detect_system_hostname);

    let state_dir = args.state_dir.unwrap_or_else(default_state_dir);
    let host_id = load_or_create_host_id(&state_dir)?;

    let handle = start_host(HostConfig {
        bind_addr,
        advertise_host: advertise_host.clone(),
        host_id: host_id.clone(),
        label: label.clone(),
        exposure_mode: exposure_mode.clone(),
        state_dir: state_dir.clone(),
        mergeon_settings_path: None,
        allow_non_tailscale_for_tests: false,
    })?;

    let initial_uri = handle.create_pairing_uri(args.pair_ttl)?;

    println!("============================================================");
    println!(" Mergeon Remote Watch (Read-Only Tailscale Host)");
    println!("============================================================");
    println!(" Host Label : {}", handle.label());
    println!(" Host ID    : {}", handle.host_id());
    println!(" Listening  : http://{}", handle.bound_addr());
    println!(
        " Advertise  : {advertise_host}:{}",
        handle.bound_addr().port()
    );
    println!(" Mode       : {:?}", handle.exposure_mode());
    println!(" State Dir  : {}", state_dir.display());
    println!("------------------------------------------------------------");
    println!(" Pairing URI (valid for {}s, one-time use):", args.pair_ttl);
    println!("   {}", initial_uri.to_uri_string());
    println!("------------------------------------------------------------");
    if io::stdin().is_terminal() {
        println!(
            " Commands: [Enter] or 'p' = new pairing URI | 's' = sessions | 'q' / Ctrl+C = quit"
        );
    } else {
        println!(" Running non-interactively. Press Ctrl+C to stop.");
    }

    let handle = Arc::new(handle);
    let running = Arc::new(AtomicBool::new(true));

    // Spawn interactive stdin command loop if running attached to a TTY.
    if io::stdin().is_terminal() {
        let cmd_handle = Arc::clone(&handle);
        let cmd_running = Arc::clone(&running);
        let pair_ttl = args.pair_ttl;
        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut line = String::new();
            let mut reader = stdin.lock();
            while cmd_running.load(Ordering::Relaxed) {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => match line.trim().to_ascii_lowercase().as_str() {
                        "" | "p" | "pair" => match cmd_handle.create_pairing_uri(pair_ttl) {
                            Ok(uri) => {
                                println!("\nNew pairing URI (valid {pair_ttl}s):");
                                println!("  {}\n", uri.to_uri_string());
                            }
                            Err(err) => eprintln!("Failed to generate pairing URI: {err}"),
                        },
                        "s" | "sessions" => {
                            let sessions = cmd_handle.list_sessions();
                            println!("\nActive paired sessions ({}):", sessions.len());
                            for s in sessions {
                                println!("  - {} ({})", s.client_label, s.session_id);
                            }
                            println!();
                        }
                        "q" | "quit" | "exit" => {
                            cmd_running.store(false, Ordering::Relaxed);
                            break;
                        }
                        other => {
                            println!("Unknown command '{other}'. Use [Enter]/p, s, or q.");
                        }
                    },
                    Err(_) => break,
                }
            }
        });
    }

    // Wait for Ctrl+C or interactive quit.
    let signal_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let wait_running = Arc::clone(&running);
    signal_rt.block_on(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        tokio::pin!(ctrl_c);
        let mut poll = tokio::time::interval(std::time::Duration::from_millis(200));
        loop {
            tokio::select! {
                _ = &mut ctrl_c => {
                    wait_running.store(false, Ordering::Relaxed);
                    break;
                }
                _ = poll.tick() => {
                    if !wait_running.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
    });

    println!("\nShutting down Mergeon Remote Watch...");
    if let Ok(owned) = Arc::try_unwrap(handle) {
        owned.shutdown();
    }
    Ok(())
}
