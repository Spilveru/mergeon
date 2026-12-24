//! Standalone headless CLI host for Mergeon Remote Watch (`mergeon-watch`).
//!
//! Subcommands:
//!   mergeon-watch [serve] [OPTIONS]          Run the read-only Tailscale host in the foreground
//!   mergeon-watch pair [--ttl <secs>]        Generate a fresh one-time pairing URI from the running daemon
//!   mergeon-watch status                     Show status and active sessions of the running daemon
//!   mergeon-watch sessions                   List paired client sessions
//!   mergeon-watch revoke <session-id>        Revoke a paired client session immediately
//!   mergeon-watch service install [OPTIONS]  Install & start a systemd --user background service (Linux)
//!   mergeon-watch service uninstall          Stop & remove the systemd --user service (Linux)
//!   mergeon-watch service status             Show systemd service + live daemon status
//!   mergeon-watch hooks install|uninstall|status  Claude Code hooks that report agent status
//!   mergeon-watch --agent-hook claude        What each Claude Code hook runs (internal)

use std::fs;
use std::io::{self, BufRead, IsTerminal};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use mergeon_agent::install::{
    claude_hooks_installed, claude_settings_path, install_claude_hooks, uninstall_claude_hooks,
    watch_hook_command,
};
use mergeon_remote_host::{
    ADMIN_TOKEN_HEADER, AdminPairRequest, AdminPairResponse, AdminRevokeRequest,
    AdminRevokeResponse, AdminStatusResponse, HostConfig, RUNTIME_FILE_NAME, RuntimeInfo,
    detect_tailscale_identity, start_host, validate_bind_addr,
};
use mergeon_remote_protocol::{DEFAULT_PORT, ExposureMode};
use uuid::Uuid;

const DEFAULT_PAIR_TTL_SECS: i64 = 600;
const DEFAULT_MAX_DEPTH: usize = 3;
const SYSTEMD_SERVICE_NAME: &str = "mergeon-watch.service";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServeOptions {
    bind: Option<SocketAddr>,
    port: u16,
    tailscale_host: Option<String>,
    label: Option<String>,
    mode: String,
    roots: Vec<String>,
    max_depth: usize,
    state_dir: Option<PathBuf>,
    pair_ttl: i64,
    /// No mandar el estado de los agentes (protocolo v3) a los clientes.
    no_agent_status: bool,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            bind: None,
            port: DEFAULT_PORT,
            tailscale_host: None,
            label: None,
            mode: "mergeon".to_string(),
            roots: Vec::new(),
            max_depth: DEFAULT_MAX_DEPTH,
            state_dir: None,
            pair_ttl: DEFAULT_PAIR_TTL_SECS,
            no_agent_status: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CliCommand {
    Help,
    Serve(ServeOptions),
    Pair {
        ttl: i64,
        state_dir: Option<PathBuf>,
    },
    Status {
        state_dir: Option<PathBuf>,
    },
    Sessions {
        state_dir: Option<PathBuf>,
    },
    Revoke {
        session_id: String,
        state_dir: Option<PathBuf>,
    },
    ServiceInstall(ServeOptions),
    ServiceUninstall,
    ServiceStatus {
        state_dir: Option<PathBuf>,
    },
    HooksInstall {
        state_dir: Option<PathBuf>,
    },
    HooksUninstall,
    HooksStatus {
        state_dir: Option<PathBuf>,
    },
}

/// Spool donde los hooks de Claude Code del host dejan el estado de cada
/// sesión, y de donde el servidor lo lee.
fn agent_spool_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("agents").join("spool")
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

fn parse_serve_options(args: &[String]) -> Result<Option<ServeOptions>> {
    let mut opts = ServeOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(None),
            "--bind" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--bind requires an <ip:port> value"))?;
                opts.bind = Some(
                    value
                        .parse::<SocketAddr>()
                        .map_err(|e| anyhow!("Invalid --bind address '{value}': {e}"))?,
                );
            }
            "--port" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--port requires a numeric port"))?;
                opts.port = value
                    .parse::<u16>()
                    .map_err(|e| anyhow!("Invalid --port '{value}': {e}"))?;
            }
            "--tailscale-host" => {
                i += 1;
                let value = args.get(i).ok_or_else(|| {
                    anyhow!("--tailscale-host requires a hostname or Tailscale IP")
                })?;
                opts.tailscale_host = Some(value.clone());
            }
            "--label" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--label requires a display name"))?;
                opts.label = Some(value.clone());
            }
            "--mode" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--mode requires one of: mergeon, roots, all"))?;
                opts.mode = value.clone();
            }
            "--root" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--root requires a directory path"))?;
                opts.roots.push(value.clone());
            }
            "--max-depth" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--max-depth requires a non-negative integer"))?;
                opts.max_depth = value
                    .parse::<usize>()
                    .map_err(|e| anyhow!("Invalid --max-depth '{value}': {e}"))?;
            }
            "--state-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--state-dir requires a directory path"))?;
                opts.state_dir = Some(PathBuf::from(value));
            }
            "--pair-ttl" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--pair-ttl requires seconds"))?;
                opts.pair_ttl = value
                    .parse::<i64>()
                    .map_err(|e| anyhow!("Invalid --pair-ttl '{value}': {e}"))?;
            }
            "--no-agent-status" => opts.no_agent_status = true,
            other => {
                bail!("Unknown argument '{other}'. Run with --help for usage.");
            }
        }
        i += 1;
    }
    Ok(Some(opts))
}

fn parse_state_dir_only(args: &[String]) -> Result<Option<Option<PathBuf>>> {
    let mut state_dir = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => return Ok(None),
            "--state-dir" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| anyhow!("--state-dir requires a directory path"))?;
                state_dir = Some(PathBuf::from(value));
            }
            other => bail!("Unknown argument '{other}'. Run with --help for usage."),
        }
        i += 1;
    }
    Ok(Some(state_dir))
}

fn parse_command(raw: &[String]) -> Result<CliCommand> {
    let Some(first) = raw.first().map(String::as_str) else {
        return Ok(CliCommand::Serve(ServeOptions::default()));
    };

    match first {
        "-h" | "--help" | "help" => Ok(CliCommand::Help),
        "serve" => match parse_serve_options(&raw[1..])? {
            Some(opts) => Ok(CliCommand::Serve(opts)),
            None => Ok(CliCommand::Help),
        },
        "pair" => {
            let mut ttl = DEFAULT_PAIR_TTL_SECS;
            let mut state_dir = None;
            let mut i = 1;
            while i < raw.len() {
                match raw[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help),
                    "--ttl" | "--pair-ttl" => {
                        i += 1;
                        let v = raw
                            .get(i)
                            .ok_or_else(|| anyhow!("--ttl requires seconds"))?;
                        ttl = v
                            .parse::<i64>()
                            .map_err(|e| anyhow!("Invalid --ttl '{v}': {e}"))?;
                    }
                    "--state-dir" => {
                        i += 1;
                        let v = raw
                            .get(i)
                            .ok_or_else(|| anyhow!("--state-dir requires a directory path"))?;
                        state_dir = Some(PathBuf::from(v));
                    }
                    other => bail!("Unknown argument '{other}'. Run with --help for usage."),
                }
                i += 1;
            }
            Ok(CliCommand::Pair { ttl, state_dir })
        }
        "status" => match parse_state_dir_only(&raw[1..])? {
            Some(state_dir) => Ok(CliCommand::Status { state_dir }),
            None => Ok(CliCommand::Help),
        },
        "sessions" => match parse_state_dir_only(&raw[1..])? {
            Some(state_dir) => Ok(CliCommand::Sessions { state_dir }),
            None => Ok(CliCommand::Help),
        },
        "revoke" => {
            let mut session_id: Option<String> = None;
            let mut state_dir = None;
            let mut i = 1;
            while i < raw.len() {
                match raw[i].as_str() {
                    "-h" | "--help" => return Ok(CliCommand::Help),
                    "--state-dir" => {
                        i += 1;
                        let v = raw
                            .get(i)
                            .ok_or_else(|| anyhow!("--state-dir requires a directory path"))?;
                        state_dir = Some(PathBuf::from(v));
                    }
                    arg if !arg.starts_with('-') && session_id.is_none() => {
                        session_id = Some(arg.to_string());
                    }
                    other => bail!("Unknown argument '{other}'. Run with --help for usage."),
                }
                i += 1;
            }
            let session_id =
                session_id.ok_or_else(|| anyhow!("Usage: mergeon-watch revoke <session-id>"))?;
            Ok(CliCommand::Revoke {
                session_id,
                state_dir,
            })
        }
        "service" => {
            let Some(action) = raw.get(1).map(String::as_str) else {
                return Ok(CliCommand::Help);
            };
            match action {
                "-h" | "--help" => Ok(CliCommand::Help),
                "install" => match parse_serve_options(&raw[2..])? {
                    Some(opts) => Ok(CliCommand::ServiceInstall(opts)),
                    None => Ok(CliCommand::Help),
                },
                "uninstall" => Ok(CliCommand::ServiceUninstall),
                "status" => match parse_state_dir_only(&raw[2..])? {
                    Some(state_dir) => Ok(CliCommand::ServiceStatus { state_dir }),
                    None => Ok(CliCommand::Help),
                },
                other => {
                    bail!(
                        "Unknown service subcommand '{other}' (expected install|uninstall|status)"
                    )
                }
            }
        }
        "hooks" => {
            let Some(action) = raw.get(1).map(String::as_str) else {
                return Ok(CliCommand::Help);
            };
            match action {
                "-h" | "--help" => Ok(CliCommand::Help),
                "install" => match parse_state_dir_only(&raw[2..])? {
                    Some(state_dir) => Ok(CliCommand::HooksInstall { state_dir }),
                    None => Ok(CliCommand::Help),
                },
                "uninstall" => Ok(CliCommand::HooksUninstall),
                "status" => match parse_state_dir_only(&raw[2..])? {
                    Some(state_dir) => Ok(CliCommand::HooksStatus { state_dir }),
                    None => Ok(CliCommand::Help),
                },
                other => {
                    bail!("Unknown hooks subcommand '{other}' (expected install|uninstall|status)")
                }
            }
        }
        arg if arg.starts_with('-') => match parse_serve_options(raw)? {
            Some(opts) => Ok(CliCommand::Serve(opts)),
            None => Ok(CliCommand::Help),
        },
        other => bail!("Unknown subcommand '{other}'. Run with --help for usage."),
    }
}

fn print_help() {
    println!(
        "\
mergeon-watch — Read-only Tailscale Remote Watch host for Mergeon

USAGE:
  mergeon-watch [serve] [OPTIONS]           Run the read-only Tailscale host in the foreground
  mergeon-watch pair [--ttl <secs>]         Generate a one-time pairing URI from the running daemon
  mergeon-watch status                      Show running daemon status and active sessions
  mergeon-watch sessions                    List paired client sessions
  mergeon-watch revoke <session-id>         Revoke a paired device session immediately
  mergeon-watch service install [OPTIONS]   Install & start a systemd --user service (Linux)
  mergeon-watch service uninstall           Stop & remove the systemd --user service (Linux)
  mergeon-watch service status              Show systemd service & daemon status
  mergeon-watch hooks install               Report Claude Code sessions on this host to paired clients
  mergeon-watch hooks uninstall             Remove those hooks from the Claude Code settings
  mergeon-watch hooks status                Show whether the hooks are installed

SERVE / SERVICE INSTALL OPTIONS:
  --bind <ip:port>          Socket address to bind (defaults to Tailscale IPv4 or 127.0.0.1)
  --port <port>             TCP port when --bind is omitted (default: {DEFAULT_PORT})
  --tailscale-host <host>   MagicDNS name or Tailscale IP advertised in pairing URIs
  --label <name>            Human-friendly host label (defaults to Tailscale or system hostname)
  --mode <mode>             Exposure mode: mergeon | roots | all (default: mergeon)
  --root <path>             Root directory to scan in 'roots' mode (repeatable)
  --max-depth <n>           Maximum scan depth for 'roots' mode (default: {DEFAULT_MAX_DEPTH})
  --state-dir <path>        Directory for host_id, sessions.json, and runtime.json
  --pair-ttl <secs>         Pairing code lifetime in seconds (default: {DEFAULT_PAIR_TTL_SECS})
  --no-agent-status         Do not send Claude Code session status to clients
  -h, --help                Show this help message

AGENT STATUS:
  `hooks install` adds hooks to ~/.claude/settings.json (or $CLAUDE_CONFIG_DIR) after
  backing the file up. Each hook writes the session's state (working, needs input,
  finished; never the prompt) under <state-dir>/agents/spool, and paired clients see
  the sessions of the repositories this host exposes. Pass the same --state-dir as
  `serve` if you use one."
    );
}

fn build_exposure_mode(opts: &ServeOptions) -> Result<ExposureMode> {
    match opts.mode.to_ascii_lowercase().as_str() {
        "mergeon" => Ok(ExposureMode::MergeonList),
        "roots" => {
            if opts.roots.is_empty() {
                bail!("--mode roots requires at least one --root <path>");
            }
            Ok(ExposureMode::RootDirectories {
                roots: opts.roots.clone(),
                max_depth: opts.max_depth,
            })
        }
        "all" => Ok(ExposureMode::BrowseAll),
        other => bail!("Invalid --mode '{other}' (expected mergeon, roots, or all)"),
    }
}

fn detect_system_hostname() -> String {
    if let Ok(host) = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")) {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(content) = fs::read_to_string("/etc/hostname") {
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "Mergeon Host".to_string()
}

fn load_runtime_info(state_dir: &Path) -> Result<RuntimeInfo> {
    let path = state_dir.join(RUNTIME_FILE_NAME);
    let raw = fs::read_to_string(&path).map_err(|_| {
        anyhow!(
            "No running mergeon-watch daemon found (missing {}). Start one with `mergeon-watch serve` or `mergeon-watch service install`.",
            path.display()
        )
    })?;
    let info: RuntimeInfo = serde_json::from_str(&raw)
        .map_err(|e| anyhow!("Corrupt runtime metadata in {}: {e}", path.display()))?;
    Ok(info)
}

fn admin_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(5)))
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into()
}

fn fetch_admin_status(state_dir: &Path) -> Result<AdminStatusResponse> {
    let info = load_runtime_info(state_dir)?;
    let url = format!("http://{}/v1/admin/status", info.bind_addr);
    let mut resp = admin_agent()
        .get(&url)
        .header(ADMIN_TOKEN_HEADER, &info.admin_token)
        .call()
        .map_err(|e| {
            anyhow!(
                "Could not reach mergeon-watch daemon at {}: {e}",
                info.bind_addr
            )
        })?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!("Daemon returned HTTP {status}: {body}");
    }
    Ok(serde_json::from_str(&body)?)
}

fn request_admin_pair(state_dir: &Path, ttl_secs: i64) -> Result<AdminPairResponse> {
    let info = load_runtime_info(state_dir)?;
    let url = format!("http://{}/v1/admin/pair", info.bind_addr);
    let payload = serde_json::to_string(&AdminPairRequest { ttl_secs })?;
    let mut resp = admin_agent()
        .post(&url)
        .header(ADMIN_TOKEN_HEADER, &info.admin_token)
        .header("content-type", "application/json")
        .send(payload.as_bytes())
        .map_err(|e| {
            anyhow!(
                "Could not reach mergeon-watch daemon at {}: {e}",
                info.bind_addr
            )
        })?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!("Daemon returned HTTP {status}: {body}");
    }
    Ok(serde_json::from_str(&body)?)
}

fn request_admin_revoke(state_dir: &Path, session_id: &str) -> Result<AdminRevokeResponse> {
    let info = load_runtime_info(state_dir)?;
    let url = format!("http://{}/v1/admin/revoke", info.bind_addr);
    let payload = serde_json::to_string(&AdminRevokeRequest {
        session_id: session_id.to_string(),
    })?;
    let mut resp = admin_agent()
        .post(&url)
        .header(ADMIN_TOKEN_HEADER, &info.admin_token)
        .header("content-type", "application/json")
        .send(payload.as_bytes())
        .map_err(|e| {
            anyhow!(
                "Could not reach mergeon-watch daemon at {}: {e}",
                info.bind_addr
            )
        })?;
    let status = resp.status().as_u16();
    let body = resp.body_mut().read_to_string()?;
    if status != 200 {
        bail!("Daemon returned HTTP {status}: {body}");
    }
    Ok(serde_json::from_str(&body)?)
}

fn cmd_serve(opts: ServeOptions) -> Result<()> {
    let exposure_mode = build_exposure_mode(&opts)?;
    let ts = detect_tailscale_identity();

    let bind_addr = if let Some(addr) = opts.bind {
        addr
    } else if let Some(ip_str) = ts.as_ref().and_then(|t| t.ipv4.as_deref()) {
        let ip: IpAddr = ip_str.parse().unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
        SocketAddr::new(ip, opts.port)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), opts.port)
    };

    validate_bind_addr(bind_addr, false)?;

    let advertise_host = opts
        .tailscale_host
        .clone()
        .or_else(|| ts.as_ref().and_then(|t| t.dns_name.clone()))
        .or_else(|| ts.as_ref().and_then(|t| t.ipv4.clone()))
        .unwrap_or_else(|| bind_addr.ip().to_string());

    let label = opts
        .label
        .clone()
        .or_else(|| ts.as_ref().and_then(|t| t.host_name.clone()))
        .unwrap_or_else(detect_system_hostname);

    let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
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
        agent_spool: (!opts.no_agent_status).then(|| agent_spool_dir(&state_dir)),
    })?;

    let initial_uri = handle.create_pairing_uri(opts.pair_ttl)?;

    println!("============================================================");
    println!(" Mergeon Remote Watch (Read-Only Tailscale Host)");
    println!("============================================================");
    println!(" Host Label : {label}");
    println!(" Host ID    : {host_id}");
    println!(" Listening  : http://{}", handle.bound_addr());
    println!(
        " Advertise  : {advertise_host}:{}",
        handle.bound_addr().port()
    );
    println!(" Mode       : {exposure_mode:?}");
    println!(" State Dir  : {}", state_dir.display());
    if opts.no_agent_status {
        println!(" Agents     : off (--no-agent-status)");
    } else if claude_settings_file().is_some_and(|path| claude_hooks_installed(&path)) {
        println!(" Agents     : on (Claude Code hooks installed)");
    } else {
        println!(" Agents     : run `mergeon-watch hooks install` to share Claude Code status");
    }
    println!("------------------------------------------------------------");
    println!(" Pairing URI (valid for {}s, one-time use):", opts.pair_ttl);
    println!("   {}", initial_uri.to_uri_string());
    println!("------------------------------------------------------------");

    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_for_ctrlc = Arc::clone(&stop_flag);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let interactive = io::stdin().is_terminal();
    if interactive {
        println!(
            " Commands: press [Enter] or 'p' for a new pairing URI, 's' for sessions, 'q' or Ctrl+C to stop."
        );
        let stop_for_stdin = Arc::clone(&stop_flag);
        let pair_ttl = opts.pair_ttl;
        let handle_ref = Arc::new(handle);
        let handle_for_stdin = Arc::clone(&handle_ref);

        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.lock().read_line(&mut line) {
                    Ok(0) => {
                        stop_for_stdin.store(true, Ordering::SeqCst);
                        break;
                    }
                    Ok(_) => {
                        let cmd = line.trim().to_ascii_lowercase();
                        match cmd.as_str() {
                            "" | "p" | "pair" => {
                                match handle_for_stdin.create_pairing_uri(pair_ttl) {
                                    Ok(uri) => {
                                        println!("\nNew pairing URI (valid for {pair_ttl}s):");
                                        println!("  {}\n", uri.to_uri_string());
                                    }
                                    Err(err) => eprintln!("Failed to generate pairing URI: {err}"),
                                }
                            }
                            "s" | "sessions" => {
                                let sessions = handle_for_stdin.list_sessions();
                                if sessions.is_empty() {
                                    println!("No active paired sessions.");
                                } else {
                                    println!("Active paired sessions ({}):", sessions.len());
                                    for s in sessions {
                                        println!(
                                            "  - {} ({}) expires_at={}",
                                            s.session_id, s.client_label, s.expires_at
                                        );
                                    }
                                }
                            }
                            "q" | "quit" | "exit" => {
                                stop_for_stdin.store(true, Ordering::SeqCst);
                                break;
                            }
                            _ => {
                                println!(
                                    "Unknown input '{cmd}'. Use [Enter]/'p' (pair), 's' (sessions), or 'q' (quit)."
                                );
                            }
                        }
                    }
                    Err(_) => {
                        stop_for_stdin.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            }
        });

        rt.block_on(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(200));
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        stop_for_ctrlc.store(true, Ordering::SeqCst);
                        break;
                    }
                    _ = tick.tick() => {
                        if stop_for_ctrlc.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                }
            }
        });

        println!("\nShutting down Mergeon Remote Watch host…");
        drop(handle_ref);
    } else {
        println!(" Running non-interactively. Run `mergeon-watch pair` anytime for a new link.");
        rt.block_on(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{SignalKind, signal};
                if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {}
                        _ = sigterm.recv() => {}
                    }
                } else {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
        });
        println!("\nShutting down Mergeon Remote Watch host…");
        handle.shutdown();
    }

    Ok(())
}

fn cmd_pair(ttl: i64, state_dir: Option<PathBuf>) -> Result<()> {
    let dir = state_dir.unwrap_or_else(default_state_dir);
    let resp = request_admin_pair(&dir, ttl)?;
    println!("Pairing URI (valid for {ttl}s, one-time use):");
    println!("  {}", resp.pairing_uri);
    Ok(())
}

fn cmd_status(state_dir: Option<PathBuf>) -> Result<()> {
    let dir = state_dir.unwrap_or_else(default_state_dir);
    let st = fetch_admin_status(&dir)?;
    println!("Mergeon Remote Watch — RUNNING");
    println!("  PID        : {}", st.pid);
    println!("  Host Label : {}", st.label);
    println!("  Host ID    : {}", st.host_id);
    println!("  Listening  : http://{}", st.bind_addr);
    println!("  Advertise  : {}", st.advertise_host);
    println!("  Mode       : {:?}", st.exposure_mode);
    println!("  Sessions   : {}", st.sessions.len());
    for s in &st.sessions {
        println!(
            "    - {} ({}) expires_at={}",
            s.session_id, s.client_label, s.expires_at
        );
    }
    Ok(())
}

fn cmd_sessions(state_dir: Option<PathBuf>) -> Result<()> {
    let dir = state_dir.unwrap_or_else(default_state_dir);
    let st = fetch_admin_status(&dir)?;
    if st.sessions.is_empty() {
        println!("No active paired sessions.");
    } else {
        println!("Active paired sessions ({}):", st.sessions.len());
        for s in st.sessions {
            println!(
                "  {}  label={:?}  created={}  last_used={}  expires={}",
                s.session_id, s.client_label, s.created_at, s.last_used_at, s.expires_at
            );
        }
    }
    Ok(())
}

fn cmd_revoke(session_id: &str, state_dir: Option<PathBuf>) -> Result<()> {
    let dir = state_dir.unwrap_or_else(default_state_dir);
    let resp = request_admin_revoke(&dir, session_id)?;
    if resp.revoked {
        println!("Revoked session {session_id}.");
    } else {
        println!("Session {session_id} was not found.");
    }
    Ok(())
}

fn systemd_quote(arg: &str) -> String {
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '='))
    {
        arg.to_string()
    } else {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

fn render_systemd_unit(exe_path: &Path, opts: &ServeOptions) -> String {
    let mut exec_parts = vec![
        systemd_quote(&exe_path.to_string_lossy()),
        "serve".to_string(),
        "--port".to_string(),
        opts.port.to_string(),
        "--mode".to_string(),
        systemd_quote(&opts.mode),
        "--max-depth".to_string(),
        opts.max_depth.to_string(),
        "--pair-ttl".to_string(),
        opts.pair_ttl.to_string(),
    ];
    if let Some(bind) = opts.bind {
        exec_parts.push("--bind".to_string());
        exec_parts.push(bind.to_string());
    }
    if let Some(ts_host) = &opts.tailscale_host {
        exec_parts.push("--tailscale-host".to_string());
        exec_parts.push(systemd_quote(ts_host));
    }
    if let Some(label) = &opts.label {
        exec_parts.push("--label".to_string());
        exec_parts.push(systemd_quote(label));
    }
    for root in &opts.roots {
        exec_parts.push("--root".to_string());
        exec_parts.push(systemd_quote(root));
    }
    if let Some(dir) = &opts.state_dir {
        exec_parts.push("--state-dir".to_string());
        exec_parts.push(systemd_quote(&dir.to_string_lossy()));
    }
    if opts.no_agent_status {
        exec_parts.push("--no-agent-status".to_string());
    }
    let exec_start = exec_parts.join(" ");

    format!(
        "\
[Unit]
Description=Mergeon Remote Watch (Read-Only Tailscale Host)
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
Restart=on-failure
RestartSec=3

[Install]
WantedBy=default.target
"
    )
}

fn systemd_unit_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("HOME environment variable is not set"))?;
    Ok(home
        .join(".config")
        .join("systemd")
        .join("user")
        .join(SYSTEMD_SERVICE_NAME))
}

fn cmd_service_install(opts: ServeOptions) -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = opts;
        bail!("`mergeon-watch service install` currently supports Linux (systemd --user) only.");
    }

    #[cfg(target_os = "linux")]
    {
        // Validate options up front before writing the unit file.
        let _ = build_exposure_mode(&opts)?;
        if let Some(addr) = opts.bind {
            validate_bind_addr(addr, false)?;
        }

        let exe = std::env::current_exe()?;
        let unit_path = systemd_unit_path()?;
        if let Some(parent) = unit_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let unit = render_systemd_unit(&exe, &opts);
        fs::write(&unit_path, unit)?;
        println!("Wrote systemd user unit: {}", unit_path.display());

        let reload = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status()?;
        if !reload.success() {
            bail!("`systemctl --user daemon-reload` failed");
        }

        let enable = Command::new("systemctl")
            .args(["--user", "enable", "--now", SYSTEMD_SERVICE_NAME])
            .status()?;
        if !enable.success() {
            bail!("`systemctl --user enable --now {SYSTEMD_SERVICE_NAME}` failed");
        }

        // Restart in case unit already existed with older options.
        let _ = Command::new("systemctl")
            .args(["--user", "restart", SYSTEMD_SERVICE_NAME])
            .status();

        // Try enabling linger so the service starts on boot without active SSH login.
        if let Ok(user) = std::env::var("USER") {
            match Command::new("loginctl")
                .args(["enable-linger", &user])
                .output()
            {
                Ok(out) if out.status.success() => {
                    println!("Enabled boot linger for user '{user}'.");
                }
                _ => {
                    println!(
                        "Note: to auto-start on boot without logging in, run: sudo loginctl enable-linger {user}"
                    );
                }
            }
        }

        // Wait briefly for the daemon to write runtime.json and answer /v1/admin/pair.
        let state_dir = opts.state_dir.unwrap_or_else(default_state_dir);
        let mut paired = None;
        for _ in 0..25 {
            if let Ok(resp) = request_admin_pair(&state_dir, opts.pair_ttl) {
                paired = Some(resp);
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        if let Some(resp) = paired {
            println!(
                "\nService is active! Pairing URI (valid for {}s):",
                opts.pair_ttl
            );
            println!("  {}", resp.pairing_uri);
            println!("\nRun `mergeon-watch pair` anytime to generate a new pairing link.");
        } else {
            println!(
                "\nService enabled. Check status with `mergeon-watch service status` or `journalctl --user -u {SYSTEMD_SERVICE_NAME}`."
            );
        }
        Ok(())
    }
}

fn cmd_service_uninstall() -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        bail!("`mergeon-watch service uninstall` currently supports Linux (systemd --user) only.");
    }

    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("systemctl")
            .args(["--user", "disable", "--now", SYSTEMD_SERVICE_NAME])
            .status();
        let unit_path = systemd_unit_path()?;
        if unit_path.exists() {
            fs::remove_file(&unit_path)?;
            println!("Removed {}", unit_path.display());
        }
        let _ = Command::new("systemctl")
            .args(["--user", "daemon-reload"])
            .status();
        println!("Uninstalled {SYSTEMD_SERVICE_NAME}.");
        Ok(())
    }
}

fn cmd_service_status(state_dir: Option<PathBuf>) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("systemctl")
            .args(["--user", "--no-pager", "status", SYSTEMD_SERVICE_NAME])
            .status();
        println!();
    }
    match cmd_status(state_dir) {
        Ok(()) => Ok(()),
        Err(err) => {
            println!("Daemon check: {err}");
            Ok(())
        }
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn claude_settings_file() -> Option<PathBuf> {
    claude_settings_path(home_dir().as_deref(), |name| std::env::var_os(name))
}

fn cmd_hooks_install(state_dir: Option<PathBuf>) -> Result<()> {
    let settings = claude_settings_file()
        .ok_or_else(|| anyhow!("Could not find the Claude Code settings (HOME is not set)"))?;
    let exe = std::env::current_exe()?;
    let command = watch_hook_command(&exe, state_dir.as_deref());
    let outcome = install_claude_hooks(&settings, &command)
        .map_err(|e| anyhow!("Could not update {}: {e}", settings.display()))?;
    let spool = agent_spool_dir(&state_dir.unwrap_or_else(default_state_dir));
    if outcome.changed {
        println!("Installed the Mergeon hooks in {}", settings.display());
    } else {
        println!(
            "The Mergeon hooks were already installed in {}",
            settings.display()
        );
    }
    if let Some(backup) = outcome.backup {
        println!("Backup of the previous file: {}", backup.display());
    }
    println!(
        "Claude Code sessions on this host now report to {}",
        spool.display()
    );
    println!("Sessions started before this keep running without status until restarted.");
    Ok(())
}

fn cmd_hooks_uninstall() -> Result<()> {
    let settings = claude_settings_file()
        .ok_or_else(|| anyhow!("Could not find the Claude Code settings (HOME is not set)"))?;
    let outcome = uninstall_claude_hooks(&settings)
        .map_err(|e| anyhow!("Could not update {}: {e}", settings.display()))?;
    if outcome.changed {
        println!("Removed the Mergeon hooks from {}", settings.display());
    } else {
        println!("No Mergeon hooks in {}", settings.display());
    }
    if let Some(backup) = outcome.backup {
        println!("Backup of the previous file: {}", backup.display());
    }
    Ok(())
}

fn cmd_hooks_status(state_dir: Option<PathBuf>) -> Result<()> {
    let spool = agent_spool_dir(&state_dir.unwrap_or_else(default_state_dir));
    match claude_settings_file() {
        Some(settings) if claude_hooks_installed(&settings) => {
            println!("Hooks    : installed in {}", settings.display());
        }
        Some(settings) => println!("Hooks    : not installed in {}", settings.display()),
        None => println!("Hooks    : unknown (HOME is not set)"),
    }
    let sessions = mergeon_agent::spool::read_all(&spool);
    println!(
        "Spool    : {} ({} sessions)",
        spool.display(),
        sessions.len()
    );
    for record in sessions {
        println!(
            "  {} {:?} {}{}",
            record.agent.label(),
            record.state,
            record.cwd,
            record
                .reason
                .map(|reason| format!(" — {reason}"))
                .unwrap_or_default()
        );
    }
    Ok(())
}

/// `mergeon-watch --agent-hook claude [--state-dir <dir>]`: lo que corre
/// cada hook de Claude Code. Nunca falla ni escribe en stdout.
fn run_agent_hook(args: &[std::ffi::OsString]) -> i32 {
    let state_dir = args
        .iter()
        .position(|arg| arg == "--state-dir")
        .and_then(|i| args.get(i + 1))
        .map(PathBuf::from)
        .unwrap_or_else(default_state_dir);
    let spool = agent_spool_dir(&state_dir);
    mergeon_agent::hook::run_with_own_spool(args, Some(&spool))
}

fn main() -> Result<()> {
    let args_os: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args_os
        .first()
        .is_some_and(|arg| arg == mergeon_agent::HOOK_FLAG)
    {
        std::process::exit(run_agent_hook(&args_os[1..]));
    }
    let raw: Vec<String> = std::env::args().skip(1).collect();
    match parse_command(&raw)? {
        CliCommand::Help => {
            print_help();
            Ok(())
        }
        CliCommand::Serve(opts) => cmd_serve(opts),
        CliCommand::Pair { ttl, state_dir } => cmd_pair(ttl, state_dir),
        CliCommand::Status { state_dir } => cmd_status(state_dir),
        CliCommand::Sessions { state_dir } => cmd_sessions(state_dir),
        CliCommand::Revoke {
            session_id,
            state_dir,
        } => cmd_revoke(&session_id, state_dir),
        CliCommand::ServiceInstall(opts) => cmd_service_install(opts),
        CliCommand::ServiceUninstall => cmd_service_uninstall(),
        CliCommand::ServiceStatus { state_dir } => cmd_service_status(state_dir),
        CliCommand::HooksInstall { state_dir } => cmd_hooks_install(state_dir),
        CliCommand::HooksUninstall => cmd_hooks_uninstall(),
        CliCommand::HooksStatus { state_dir } => cmd_hooks_status(state_dir),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subcommands_and_backward_compatible_flags() {
        assert_eq!(
            parse_command(&[]).unwrap(),
            CliCommand::Serve(ServeOptions::default())
        );
        assert_eq!(
            parse_command(&[
                "--mode".into(),
                "all".into(),
                "--port".into(),
                "7500".into()
            ])
            .unwrap(),
            CliCommand::Serve(ServeOptions {
                mode: "all".into(),
                port: 7500,
                ..Default::default()
            })
        );
        assert_eq!(
            parse_command(&["pair".into(), "--ttl".into(), "300".into()]).unwrap(),
            CliCommand::Pair {
                ttl: 300,
                state_dir: None
            }
        );
        assert_eq!(
            parse_command(&["status".into()]).unwrap(),
            CliCommand::Status { state_dir: None }
        );
        assert_eq!(
            parse_command(&["revoke".into(), "sess-123".into()]).unwrap(),
            CliCommand::Revoke {
                session_id: "sess-123".into(),
                state_dir: None
            }
        );
        assert_eq!(
            parse_command(&[
                "service".into(),
                "install".into(),
                "--mode".into(),
                "roots".into(),
                "--root".into(),
                "/home/ubuntu/proyectos".into(),
            ])
            .unwrap(),
            CliCommand::ServiceInstall(ServeOptions {
                mode: "roots".into(),
                roots: vec!["/home/ubuntu/proyectos".into()],
                ..Default::default()
            })
        );
        assert_eq!(
            parse_command(&["serve".into(), "--no-agent-status".into()]).unwrap(),
            CliCommand::Serve(ServeOptions {
                no_agent_status: true,
                ..Default::default()
            })
        );
        assert_eq!(
            parse_command(&[
                "hooks".into(),
                "install".into(),
                "--state-dir".into(),
                "/srv/mw".into()
            ])
            .unwrap(),
            CliCommand::HooksInstall {
                state_dir: Some("/srv/mw".into())
            }
        );
        assert_eq!(
            parse_command(&["hooks".into(), "uninstall".into()]).unwrap(),
            CliCommand::HooksUninstall
        );
        assert_eq!(
            parse_command(&["hooks".into(), "status".into()]).unwrap(),
            CliCommand::HooksStatus { state_dir: None }
        );
        assert!(parse_command(&["hooks".into(), "frobnicate".into()]).is_err());
    }

    #[test]
    fn agent_status_lives_under_the_state_dir() {
        assert_eq!(
            agent_spool_dir(Path::new("/srv/mw")),
            Path::new("/srv/mw/agents/spool")
        );
    }

    #[test]
    fn renders_clean_systemd_unit() {
        let unit = render_systemd_unit(
            Path::new("/home/ubuntu/.local/bin/mergeon-watch"),
            &ServeOptions {
                mode: "roots".into(),
                roots: vec!["/home/ubuntu/my projects".into()],
                label: Some("vps-dev".into()),
                ..Default::default()
            },
        );
        assert!(unit.contains("ExecStart=/home/ubuntu/.local/bin/mergeon-watch serve"));
        assert!(unit.contains("--root \"/home/ubuntu/my projects\""));
        assert!(unit.contains("--label vps-dev"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(!unit.contains("--no-agent-status"));
        let unit = render_systemd_unit(
            Path::new("/usr/bin/mergeon-watch"),
            &ServeOptions {
                no_agent_status: true,
                ..Default::default()
            },
        );
        assert!(unit.contains(" --no-agent-status"));
    }
}
