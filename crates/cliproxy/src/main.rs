mod discovery;
mod dotenv;
mod home;
mod tui;

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{ArgAction, CommandFactory, FromArgMatches, Parser};
use cliproxy_internal::config::Config;
use cliproxy_internal::gateway::listener::bind;
use cliproxy_internal::providers::Executors;
use cliproxy_internal::providers::claude::{ClaudeExecutor, DEFAULT_BASE_URL};
use cliproxy_internal::runtime::Runtime;

/// Same strings as the management `X-CPA-*` headers.
const VERSION: &str = concat!("cliproxy-rs-", env!("CARGO_PKG_VERSION"));
const COMMIT: &str = match option_env!("CPA_COMMIT") {
    Some(v) => v,
    None => "none",
};
const BUILD_DATE: &str = match option_env!("CPA_BUILD_DATE") {
    Some(v) => v,
    None => "unknown",
};

fn banner() -> String {
    format!("CLIProxyAPI Version: {VERSION}, Commit: {COMMIT}, BuiltAt: {BUILD_DATE}")
}

/// Flags mirror CLIProxyAPI. Go's single-dash long flags (`-config`) are accepted.
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Configure File Path
    #[arg(long, default_value = "")]
    config: String,
    /// Check the config file, report errors and unknown settings, and exit without starting or writing anything
    #[arg(long)]
    check_config: bool,
    /// Write process logs to this file (10 MiB rotation), without a shell wrapper.
    #[arg(long)]
    log_file: Option<PathBuf>,
    /// Change to this directory first, before reading .env or relative paths.
    #[arg(long)]
    working_dir: Option<PathBuf>,
    /// Log in to Claude using browser OAuth and PKCE.
    #[arg(long)]
    claude_login: bool,
    /// Login to Codex using OAuth
    #[arg(long)]
    codex_login: bool,
    /// Login to Codex using device code flow
    #[arg(long)]
    codex_device_login: bool,
    /// Don't open browser automatically for OAuth
    #[arg(long)]
    no_browser: bool,
    /// Override OAuth callback port (defaults to provider-specific port)
    #[arg(long, default_value_t = 0)]
    oauth_callback_port: u16,
    /// Removed: Antigravity is no longer supported (exits with migration guidance)
    #[arg(long, hide = true)]
    antigravity_login: bool,
    /// Removed: Kimi is no longer supported (exits with migration guidance)
    #[arg(long, hide = true)]
    kimi_login: bool,
    /// Removed: Kimi is no longer supported (exits with migration guidance)
    #[arg(long, hide = true)]
    kimi_ai_login: bool,
    /// Login to xAI using OAuth
    #[arg(long)]
    xai_login: bool,
    /// Removed: Devin is no longer supported (exits with migration guidance)
    #[arg(long, hide = true)]
    devin_login: bool,
    /// Login to Meta using OAuth
    #[arg(long)]
    meta_login: bool,
    /// Discover local AI gateways and CPA instances on the LAN
    #[arg(long)]
    discover: bool,
    /// Timeout in seconds for LAN discovery (default 3s)
    #[arg(long, default_value_t = 3, value_parser = go_int)]
    discover_timeout: i64,
    /// Output discovered gateways in JSON format
    #[arg(long)]
    discover_json: bool,
    /// DNS-SD service type for LAN discovery (default _ai-gateway._tcp)
    #[arg(long, default_value = "")]
    discover_service_type: String,
    /// Comma-separated interface names to scan during LAN discovery
    #[arg(long, action = ArgAction::Append)]
    discover_include: Vec<String>,
    /// Comma-separated interface names to skip during LAN discovery
    #[arg(long, action = ArgAction::Append)]
    discover_exclude: Vec<String>,
    /// Removed: Vertex AI is no longer supported (exits with migration guidance)
    #[arg(long, hide = true, default_value = "")]
    vertex_import: String,
    /// Removed with -vertex-import
    #[arg(long, hide = true, default_value = "")]
    vertex_import_prefix: String,
    /// Bind Sign in with ChatGPT (SIWC) credentials to a Codex credential file
    #[arg(long, default_value = "")]
    siwc_bind: String,
    /// Management password accepted from loopback clients only.
    #[arg(long, hide = true, default_value = "")]
    password: String,
    /// Home control plane JWT for mTLS certificate bootstrap and connection
    #[arg(long, default_value = "")]
    home_jwt: String,
    /// Disable Home CLUSTER NODES discovery and keep using the configured -home-jwt address
    #[arg(long)]
    home_disable_cluster_discovery: bool,
    /// Start with terminal management UI
    #[arg(long)]
    tui: bool,
    /// In TUI mode, start an embedded local server
    #[arg(long)]
    standalone: bool,
    /// Base URL of remote management API for TUI client mode (e.g. https://proxy.example.com)
    #[arg(long, default_value = "")]
    management_base_url: String,
    /// Use embedded models.json and codex_client_models.json only, skip remote model catalog fetching
    #[arg(long)]
    local_model: bool,
}

/// Go's `discover` subcommand flag set.
#[derive(Parser)]
#[command(name = "discover")]
struct DiscoverArgs {
    /// Discovery timeout in seconds
    #[arg(long, default_value_t = 3, value_parser = go_int)]
    timeout: i64,
    /// Output in JSON format
    #[arg(long)]
    json: bool,
    /// DNS-SD service type (default _ai-gateway._tcp)
    #[arg(long, default_value = "")]
    service_type: String,
    /// Configure File Path
    #[arg(long, default_value = "")]
    config: String,
    /// Comma-separated interface names to scan (overrides default physical LAN filter)
    #[arg(long, action = ArgAction::Append)]
    include: Vec<String>,
    /// Comma-separated interface names to skip
    #[arg(long, action = ArgAction::Append)]
    exclude: Vec<String>,
}

/// Rewrites a command line parsed by Go's `flag` package into clap's form. Go decides
/// which token is a value (a non-boolean flag takes the next token even when it starts
/// with `-`), booleans accept `=value`, a repeated scalar keeps its last value, and
/// parsing stops at the first operand or `--`; Go ignores everything after that.
/// Unknown or malformed flags are passed on for clap to report.
fn go_flags(cmd: &clap::Command, args: impl IntoIterator<Item = String>) -> Result<Vec<String>, String> {
    let mut args = args.into_iter();
    let mut out: Vec<String> = args.next().into_iter().collect();
    let args: Vec<String> = args.collect();
    let mut bools: Vec<(String, bool)> = Vec::new();
    let mut scalars: Vec<(String, String)> = Vec::new();
    let mut appended: Vec<String> = Vec::new();
    let mut tail = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--" || arg.len() < 2 || !arg.starts_with('-') {
            break;
        }
        let bare = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        let (name, value) = match bare.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (bare, None),
        };
        let known = cmd.get_arguments().find(|a| a.get_long() == Some(name));
        let Some(flag) = known.filter(|_| !name.is_empty() && !name.starts_with(['-', '='])) else {
            tail = Some(if matches!(name, "h" | "help") {
                "--help".to_owned()
            } else {
                format!("--{bare}")
            });
            break;
        };
        if !flag.get_action().takes_values() {
            match value.map(go_parse_bool) {
                None => upsert(&mut bools, name, true),
                Some(Some(b)) => upsert(&mut bools, name, b),
                Some(None) => {
                    tail = Some(format!("--{bare}"));
                    break;
                }
            }
            continue;
        }
        let value = match value {
            Some(v) => v.to_owned(),
            None if i < args.len() => {
                i += 1;
                args[i - 1].clone()
            }
            None => {
                tail = Some(format!("--{name}"));
                break;
            }
        };
        if matches!(flag.get_action(), ArgAction::Append) {
            appended.push(format!("--{name}={value}"));
        } else {
            upsert(&mut scalars, name, value);
        }
    }
    out.extend(bools.into_iter().filter(|(_, on)| *on).map(|(n, _)| format!("--{n}")));
    out.extend(scalars.into_iter().map(|(n, v)| format!("--{n}={v}")));
    out.extend(appended);
    out.extend(tail);
    Ok(out)
}

fn upsert<T>(list: &mut Vec<(String, T)>, name: &str, value: T) {
    match list.iter_mut().find(|(n, _)| n == name) {
        Some(slot) => slot.1 = value,
        None => list.push((name.to_owned(), value)),
    }
}

/// Go `strconv.ParseInt(s, 0, 64)`, as `flag.Int` parses: sign, `0x`/`0o`/`0b`/`0`
/// prefixes and digit-separating underscores.
fn go_int(s: &str) -> Result<i64, String> {
    let err = || format!("invalid value {s:?}: parse error");
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let lower = digits.to_ascii_lowercase();
    // A base prefix (or the leading 0 of an octal literal) counts as a digit before an
    // underscore, as in strconv's underscoreOK.
    let (radix, body, prefixed) = match lower.as_bytes() {
        [b'0', b'x', ..] => (16, &lower[2..], true),
        [b'0', b'o', ..] => (8, &lower[2..], true),
        [b'0', b'b', ..] => (2, &lower[2..], true),
        [b'0', _, ..] => (8, &lower[1..], true),
        _ => (10, lower.as_str(), false),
    };
    if body.is_empty() || (body.starts_with('_') && !prefixed) || body.ends_with('_') || body.contains("__") {
        return Err(err());
    }
    let magnitude = i128::from_str_radix(&body.replace('_', ""), radix).map_err(|_| err())?;
    i64::try_from(if neg { -magnitude } else { magnitude }).map_err(|_| err())
}

/// Go `strconv.ParseBool`.
fn go_parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Go `argvEnablesBoolFlag`: a pre-parse scan (stops at the first non-flag) used to
/// keep stdout clean for `--discover-json`.
fn argv_enables_bool_flag(args: &[String], name: &str) -> bool {
    const BOOL_FLAGS: [&str; 17] = [
        "check-config",
        "codex-login",
        "codex-device-login",
        "claude-login",
        "no-browser",
        "antigravity-login",
        "kimi-login",
        "kimi-ai-login",
        "xai-login",
        "devin-login",
        "meta-login",
        "discover",
        "discover-json",
        "home-disable-cluster-discovery",
        "tui",
        "standalone",
        "local-model",
    ];
    let mut enabled = false;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" || arg == "-" || !arg.starts_with('-') {
            break;
        }
        let bare = arg.strip_prefix('-').unwrap_or(arg);
        let bare = bare.strip_prefix('-').unwrap_or(bare);
        let (flag, value) = match bare.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (bare, None),
        };
        if flag == name {
            match value {
                None => enabled = true,
                Some(v) => enabled = go_parse_bool(v).unwrap_or(enabled),
            }
        }
        if value.is_none()
            && !flag.is_empty()
            && !BOOL_FLAGS.contains(&flag)
            && args
                .get(i + 1)
                .is_some_and(|n| n != "--" && (builtin_flag(flag) || !is_discover_flag(n)))
        {
            i += 1;
        }
        i += 1;
    }
    enabled
}

/// The value of the built-in flag `wanted` (`-flag V`, `--flag V`, `-flag=V`,
/// `--flag=V`; the last one wins), read from the raw arguments for what must happen
/// before the parse: `-working-dir` changes the directory before `.env` or any relative
/// path is read, and `-log-file` opens before the runtime starts. Like Go's parse it
/// stops at the first operand or `--`, and built-in value flags take the next token. A
/// flag the binary does not define is read as taking the next token unless that token
/// is a flag; the full parse then refuses it.
fn prescan_value(args: &[String], wanted: &str) -> Option<String> {
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--" || arg.len() < 2 || !arg.starts_with('-') {
            break;
        }
        let bare = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        let (name, value) = match bare.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (bare, None),
        };
        if value.is_some() {
            if name == wanted {
                found = value.map(str::to_owned);
            }
            continue;
        }
        let Some(next) = args.get(i) else { break };
        let takes_value = match Args::command().get_arguments().find(|a| a.get_long() == Some(name)) {
            Some(flag) => flag.get_action().takes_values(),
            None => !next.starts_with('-'),
        };
        if takes_value {
            if name == wanted {
                found = Some(next.clone());
            }
            i += 1;
        }
    }
    found
}

/// The config path for sizing the runtime before the parse: the `-config` value from a
/// raw scan of the arguments (up to `--`), else `./config.yaml`.
fn prescan_config_path(args: &[String]) -> PathBuf {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "--" => break,
            "-config" | "--config" => {
                if let Some(path) = args.get(i + 1) {
                    return PathBuf::from(path);
                }
                break;
            }
            _ => {
                if let Some(path) = arg.strip_prefix("-config=").or_else(|| arg.strip_prefix("--config=")) {
                    return PathBuf::from(path);
                }
            }
        }
        i += 1;
    }
    match std::env::current_dir() {
        Ok(wd) => wd.join("config.yaml"),
        Err(_) => PathBuf::from("config.yaml"),
    }
}

/// Whether the binary itself defines `name`.
fn builtin_flag(name: &str) -> bool {
    static NAMES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        Args::command()
            .get_arguments()
            .filter_map(|a| a.get_long().map(str::to_owned))
            .collect()
    });
    NAMES.iter().any(|n| n == name)
}

/// `-discover` or `-discover-json`, with one or two dashes and an optional value.
fn is_discover_flag(arg: &str) -> bool {
    let Some(bare) = arg.strip_prefix('-') else {
        return false;
    };
    let bare = bare.strip_prefix('-').unwrap_or(bare);
    let flag = bare.split_once('=').map_or(bare, |(f, _)| f);
    matches!(flag, "discover" | "discover-json")
}

/// Go's `appendCSV` flag function: each occurrence is split and appended.
fn csv_flags(values: &[String]) -> Vec<String> {
    values
        .iter()
        .flat_map(|v| discovery::cli::parse_interface_list(std::slice::from_ref(v)))
        .collect()
}

fn discover_options(
    timeout: i64,
    json: bool,
    service_type: String,
    config: &str,
    cli: (Vec<String>, Vec<String>),
) -> discovery::cli::Options {
    // CLI filters replace the file's, as in Go, so only an unfiltered scan needs them.
    let file = if cli.0.is_empty() && cli.1.is_empty() {
        discovery::cli::load_scan_filters(config).unwrap_or_else(|e| {
            eprintln!("{e}");
            std::process::exit(1)
        })
    } else {
        Default::default()
    };
    let (include, exclude) = discovery::cli::resolve_filters(cli, file);
    discovery::cli::Options {
        timeout: Duration::from_secs(timeout.clamp(0, 3600) as u64),
        json,
        service_type,
        include,
        exclude,
    }
}

/// A personal proxy spends its time waiting on upstreams, so two workers serve hundreds
/// of requests per second, and each extra worker can hold its own glibc arena. The
/// blocking pool keeps tokio's default ceiling (512): its threads start on demand and
/// exit after 10 idle seconds.
fn runtime(config: Option<&Path>) -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads(config))
        .enable_all()
        .build()
}

/// `worker-threads` as written in `path`, if any.
fn configured_workers(path: &Path) -> Option<u64> {
    let raw = std::fs::read_to_string(path).ok()?;
    let doc = cliproxy_internal::config::parse_yaml(&raw).ok()?;
    doc.get("worker-threads")?.as_u64()
}

/// `TOKIO_WORKER_THREADS`, else `worker-threads` in `config` (read once at start), else
/// the smaller of the CPU count and 2.
fn worker_threads(config: Option<&Path>) -> usize {
    let positive = |n: u64| usize::try_from(n).ok().filter(|n| *n > 0);
    if let Ok(raw) = std::env::var("TOKIO_WORKER_THREADS") {
        match raw.trim().parse().ok().and_then(positive) {
            Some(n) => return n,
            None => tracing::warn!("ignoring TOKIO_WORKER_THREADS={raw:?}: not a positive number"),
        }
    }
    let configured = config.and_then(configured_workers).and_then(positive);
    configured.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get().min(2)))
}

/// Waits for Ctrl+C or SIGTERM, Go's `signal.NotifyContext(SIGINT, SIGTERM)`.
async fn shutdown_signal() {
    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler installs");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

/// Every SIGINT and SIGTERM from now on, one message each: the first stops the server,
/// a second one during a shutdown drain closes what still runs. One set of handlers,
/// registered here, serves both, so no signal falls between them.
fn shutdown_signals() -> tokio::sync::mpsc::UnboundedReceiver<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT handler installs");
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler installs");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = term.recv() => {}
            }
            if tx.send(()).is_err() {
                return;
            }
        }
    });
    rx
}

/// `-check-config`: what loading `path` and starting on it would refuse, without
/// [`Config::load`]'s write of the hashed management key. Unknown settings are reported,
/// next to an error too, but are no error.
fn check_config(path: &Path) -> anyhow::Result<()> {
    let context = || format!("failed to load config {}", path.display());
    let text = std::fs::read_to_string(path).with_context(context)?;
    if let Ok(document) = cliproxy_internal::config::ConfigDocument::parse(&text) {
        for key in cliproxy_internal::config::unknown_keys(document.value()) {
            println!("unknown setting (no effect): {key}");
        }
    }
    let config = Config::parse(&text).with_context(context)?;
    cliproxy_internal::storage::HistorySettings::from_config(&config)?;
    cliproxy_internal::gateway::listener::tls_acceptor(&config)?;
    // A missing directory is no error: the start creates it.
    auth_dir_exists(&config.auth_dir)?;
    println!("{}: no errors", path.display());
    Ok(())
}

/// Go `LoadConfigOptional`: in cloud deploy mode a missing, empty or undecodable file
/// is an empty config (the server then stands by).
fn load_config(path: &Path, optional: bool) -> anyhow::Result<Config> {
    let loaded = Config::load(path).with_context(|| format!("failed to load config {}", path.display()));
    match loaded {
        Err(e) if optional => {
            let missing = std::fs::read(path).map_or(true, |b| String::from_utf8_lossy(&b).trim().is_empty());
            if !missing {
                // ponytail: Go stays fatal for its post-decode validations (trusted
                // proxies, weights, in-flight); cpa-core reports both kinds alike, so
                // cloud mode stands by on every load error and logs it.
                tracing::error!("{e:#}");
            }
            Config::parse("")
        }
        other => other,
    }
}

/// Go's cloud-deploy check of the config file (main.go, `isCloudDeploy`).
fn cloud_config_present(path: &Path, config: &Config) -> bool {
    let (present, message) = match std::fs::metadata(path) {
        Err(_) => (
            false,
            "Cloud deploy mode: No configuration file detected; standing by for configuration",
        ),
        Ok(m) if m.is_dir() => (
            false,
            "Cloud deploy mode: Config path is a directory; standing by for configuration",
        ),
        Ok(_) if config.port == 0 => (
            false,
            "Cloud deploy mode: Configuration file is empty or invalid; standing by for valid configuration",
        ),
        Ok(_) => (true, "Cloud deploy mode: Configuration file detected; starting service"),
    };
    tracing::info!("{message}");
    present
}

/// Go `cmd.WaitForCloudDeploy`.
async fn wait_for_cloud_deploy() {
    tracing::info!(
        "Cloud deploy mode: No config found; standing by for configuration. API server is not started. Press Ctrl+C to exit."
    );
    shutdown_signal().await;
    tracing::info!("Cloud deploy mode: Shutdown signal received; exiting");
}

/// Go `flag.ExitOnError` after a parse error: the message, the usage, exit 2.
fn flag_error(cmd: &mut clap::Command, message: &str) -> ! {
    eprintln!("{message}");
    eprint!("{}", cmd.render_help());
    std::process::exit(2);
}

/// glibc raises its mmap threshold to the size of each large block a process frees, up
/// to 32 MiB. After the first multi-megabyte request, request-sized buffers come from the
/// heap arenas instead, and an arena returns memory to the system only from its top, so
/// a burst of large requests keeps its peak resident long after the requests end.
/// Fixing the threshold at glibc's default keeps every buffer of 128 KiB or more in its
/// own mapping, returned when it is freed. An operator's own `MALLOC_MMAP_THRESHOLD_` or
/// `glibc.malloc.mmap_threshold` tunable wins.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn return_large_buffers() {
    let tuned = std::env::var_os("MALLOC_MMAP_THRESHOLD_").is_some()
        || std::env::var("GLIBC_TUNABLES").is_ok_and(|t| t.contains("glibc.malloc.mmap_threshold"));
    if !tuned {
        // SAFETY: mallopt only changes allocator parameters; no other thread runs yet.
        unsafe { libc::mallopt(libc::M_MMAP_THRESHOLD, 128 << 10) };
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn return_large_buffers() {}

fn main() -> anyhow::Result<()> {
    return_large_buffers();
    cliproxy_internal::gateway::logging::init();
    let raw: Vec<String> = std::env::args().collect();
    // First, so .env, the default config and relative paths resolve there.
    let working_dir = prescan_value(&raw[1..], "working-dir");
    if let Some(dir) = &working_dir {
        std::env::set_current_dir(dir).with_context(|| format!("change to working directory {dir:?}"))?;
    }
    // Before anything that writes, starts threads or reads `.env`: the full parse decides
    // whether the flag is on, or refuses the command line.
    let named = |arg: &String| arg.trim_start_matches('-').split('=').next() == Some("check-config");
    if raw[1..].iter().any(named) {
        let mut cmd = Args::command();
        let flags = go_flags(&cmd, raw.clone()).unwrap_or_else(|e| flag_error(&mut cmd, &e));
        let args = Args::parse_from(flags);
        if args.check_config {
            let path = if args.config.is_empty() {
                "config.yaml"
            } else {
                &args.config
            };
            return check_config(Path::new(path));
        }
    }
    // Next, relative to that directory, so every line from here on reaches the file:
    // sizing the runtime can warn.
    // An empty value is left for the parse to reject.
    let log_file = prescan_value(&raw[1..], "log-file");
    if let Some(path) = log_file.as_deref().filter(|p| !p.is_empty()) {
        cliproxy_internal::gateway::logging::set_log_file(path.into()).context("open process log")?;
    }
    if raw.get(1).map(String::as_str) == Some("discover") {
        let flags = go_flags(&DiscoverArgs::command(), raw.into_iter().skip(1))
            .unwrap_or_else(|e| flag_error(&mut DiscoverArgs::command(), &e));
        let args = DiscoverArgs::parse_from(flags);
        if !args.json {
            eprintln!("{}", banner());
        }
        let cli = (csv_flags(&args.include), csv_flags(&args.exclude));
        let opts = discover_options(args.timeout, args.json, args.service_type, &args.config, cli);
        std::process::exit(runtime(None)?.block_on(discovery::cli::discover(&opts)));
    }
    if !argv_enables_bool_flag(&raw[1..], "discover-json") {
        println!("{}", banner());
    }
    // Go `isDiscoverMode`: discovery does not read .env.
    let discover_mode =
        argv_enables_bool_flag(&raw[1..], "discover-json") || argv_enables_bool_flag(&raw[1..], "discover");
    // Before the runtime starts: setting variables is only sound single-threaded.
    if !discover_mode {
        dotenv::load_from_working_dir();
    }
    let runtime = runtime(Some(&prescan_config_path(&raw[1..])))?;
    let mut cmd = Args::command();
    let flags = go_flags(&cmd, raw).unwrap_or_else(|e| flag_error(&mut cmd, &e));
    let matches = cmd.clone().get_matches_from(flags);
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if args.discover || args.discover_json {
        let cli = (csv_flags(&args.discover_include), csv_flags(&args.discover_exclude));
        let opts = discover_options(
            args.discover_timeout,
            args.discover_json,
            args.discover_service_type.clone(),
            &args.config,
            cli,
        );
        std::process::exit(runtime.block_on(discovery::cli::discover(&opts)));
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    runtime.spawn(heap_trim::run());
    let file_log = args.log_file.is_some();
    let result = runtime.block_on(run(args));
    if file_log && let Err(error) = &result {
        tracing::error!("{error:#}");
    }
    result
}

/// glibc keeps the memory that request handling frees in its per-thread arenas and only
/// returns the top of each arena to the kernel, so after a burst of large prompts the
/// process stays near its peak size while most of that memory is free. `malloc_trim`
/// hands the free pages of every arena back. Trimming under load costs page faults on
/// the next requests, so it runs once the process goes quiet (under 50 ms of CPU in five
/// seconds), and at least once a minute while busy. It trims once after startup, then
/// parks until a response or a WebSocket turn ends: with no requests, no timer and no wakeup. The trim
/// itself runs on the blocking pool, off the two request threads.
///
/// Cost per request: the response body is boxed once more, and its drop does one
/// atomic load (plus a wakeup when the task is parked).
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod heap_trim {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use axum::body::{Body, Bytes, HttpBody};

    const TICK: Duration = Duration::from_secs(5);
    const QUIET: Duration = Duration::from_millis(50);
    const MAX_GAP: u32 = 12;

    fn cpu_time() -> Duration {
        // SAFETY: getrusage writes only into the struct it is given.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
        tv(usage.ru_utime) + tv(usage.ru_stime)
    }

    pub async fn run() {
        loop {
            let (mut last, mut ticks) = (cpu_time(), 0);
            loop {
                tokio::time::sleep(TICK).await;
                let now = cpu_time();
                let quiet = now.saturating_sub(last) < QUIET;
                last = now;
                ticks += 1;
                if quiet || ticks >= MAX_GAP {
                    // Milliseconds to tens of ms on a large heap: not on a request thread.
                    // SAFETY: malloc_trim only releases the allocator's own free memory.
                    let _ = tokio::task::spawn_blocking(|| unsafe { libc::malloc_trim(0) }).await;
                    ticks = 0;
                }
                if quiet {
                    break;
                }
            }
            cliproxy_internal::protocol::idle::park().await;
        }
    }

    /// Wakes the parked task when a response body is done (sent, or dropped with the
    /// connection).
    pub fn layer(app: axum::Router) -> axum::Router {
        app.layer(tower::util::MapResponseLayer::new(|res: axum::response::Response| {
            res.map(|body| Body::new(Done(body)))
        }))
    }

    struct Done(Body);

    impl HttpBody for Done {
        type Data = Bytes;
        type Error = axum::Error;

        fn poll_frame(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<http_body::Frame<Bytes>, axum::Error>>> {
            Pin::new(&mut self.get_mut().0).poll_frame(cx)
        }

        fn is_end_stream(&self) -> bool {
            self.0.is_end_stream()
        }

        fn size_hint(&self) -> http_body::SizeHint {
            self.0.size_hint()
        }
    }

    impl Drop for Done {
        fn drop(&mut self) {
            cliproxy_internal::protocol::idle::activity();
        }
    }
}

async fn run(args: Args) -> anyhow::Result<()> {
    // An explicit remote URL makes `-tui` a pure management client: it needs no local
    // config, store or Home bootstrap (Go loads them first and can fail or wait there).
    // Login and import flags still run first, as in Go.
    if args.tui && !args.standalone && !args.management_base_url.trim().is_empty() && !command_mode(&args) {
        remote_tui(args.management_base_url.trim().to_owned(), args.password).await;
        return Ok(());
    }
    let wd = std::env::current_dir()?;
    let home_jwt = [
        args.home_jwt.clone(),
        std::env::var("HOME_JWT").unwrap_or_default(),
        std::env::var("home_jwt").unwrap_or_default(),
    ];
    // Go: the flag, else HOME_JWT / home_jwt.
    let home_jwt = home_jwt
        .iter()
        .map(|v| v.trim())
        .find(|v| !v.is_empty())
        .map(str::to_owned);
    // Go's remote config and credential stores (PGSTORE_*, OBJECTSTORE_*, GITSTORE_*)
    // are not supported (#222); one that is configured stops the server rather than
    // starting it on local files the operator does not expect.
    if home_jwt.is_none()
        && let Err(line) = cliproxy_internal::storage::refuse_go_store_env(&|key| std::env::var(key).ok())
    {
        tracing::error!("{line}");
        return Ok(());
    }
    let config_path = if args.config.is_empty() {
        wd.join("config.yaml")
    } else {
        PathBuf::from(&args.config)
    };
    let cloud = std::env::var("DEPLOY").is_ok_and(|v| v == "cloud");
    // Go main: with a Home JWT the config comes from Home; the config path stays for
    // downstream components but need not exist.
    let (config, home_config) = match &home_jwt {
        Some(jwt) => match home::bootstrap(jwt, args.home_disable_cluster_discovery).await {
            Ok((home_config, config)) => (config, Some(home_config)),
            Err(line) => {
                tracing::error!("{line}");
                return Ok(());
            }
        },
        None => (load_config(&config_path, cloud)?, None),
    };
    // The runtime was sized from -config (or ./config.yaml) before Home supplied the
    // config it now runs on.
    if home_config.is_some()
        && std::env::var_os("TOKIO_WORKER_THREADS").is_none()
        && let Some(n) = config
            .document
            .get("worker-threads")
            .and_then(serde_yaml_ng::Value::as_u64)
        && usize::try_from(n).ok() != Some(tokio::runtime::Handle::current().metrics().num_workers())
    {
        let source = match &home_config {
            Some(_) => "the config Home supplies".to_owned(),
            None => config_path.display().to_string(),
        };
        tracing::warn!(
            "worker-threads in {source} is ignored: it is read only from -config/./config.yaml; set TOKIO_WORKER_THREADS"
        );
    }
    let config_present = match &home_config {
        // Go: `configFileExists = cfg.Port != 0` for a config loaded from Home.
        Some(_) => !cloud || config.port != 0,
        None => !cloud || cloud_config_present(&config_path, &config),
    };
    // Go ConfigureLogOutput and SetLogLevel, before any login command.
    cliproxy_internal::gateway::logging::configure(&config);
    tracing::info!("{}", banner());
    config.warn_unknown_keys();
    let ran = command(&args, &config).await;
    if !matches!(ran, Ok(Ran::Nothing)) {
        return ran.map(|_| ());
    }
    if !config_present {
        wait_for_cloud_deploy().await;
        return Ok(());
    }
    if args.local_model && (!args.tui || args.standalone) {
        tracing::info!("Local model mode: using embedded model catalogs, remote model updates disabled");
    }
    if args.tui {
        if args.standalone {
            standalone_tui(config, config_path, args.password, args.local_model, home_config).await;
        } else {
            let base = resolve_management_base_url(&args.management_base_url, &config);
            remote_tui(base, args.password).await;
        }
        return Ok(());
    }
    serve(
        config,
        config_path,
        args.password,
        args.local_model,
        home_config,
        shutdown_signals(),
        None,
    )
    .await
}

/// Go's `commandMode`: a login or import flag is set.
fn command_mode(args: &Args) -> bool {
    !args.vertex_import.is_empty()
        || !args.siwc_bind.is_empty()
        || args.antigravity_login
        || args.codex_login
        || args.codex_device_login
        || args.claude_login
        || args.kimi_login
        || args.kimi_ai_login
        || args.xai_login
        || args.devin_login
        || args.meta_login
}

/// Go's TUI client mode: a pure management client; the server runs elsewhere.
async fn remote_tui(base: String, password: String) {
    let run = tokio::task::spawn_blocking(move || tui::run(&base, &password, None, io::stdout())).await;
    if let Err(e) = run.map_err(io::Error::other).and_then(|r| r) {
        eprintln!("TUI error: {e}");
    }
}

/// Go `resolveManagementBaseURL`: the flag, then `remote-management.base-url`, then
/// the local server's port (8317 when unset).
fn resolve_management_base_url(flag: &str, config: &Config) -> String {
    let configured = config
        .document
        .get("management")
        .and_then(|m| m.get("base-url"))
        .and_then(serde_yaml_ng::Value::as_str)
        .unwrap_or_default();
    management_base_url(flag, configured, i64::from(config.port))
}

fn management_base_url(flag: &str, configured: &str, port: i64) -> String {
    for url in [flag, configured] {
        if !url.trim().is_empty() {
            return url.trim().to_owned();
        }
    }
    format!("http://127.0.0.1:{}", if port > 0 { port } else { 8317 })
}

/// Go's standalone TUI points stdout and stderr at /dev/null while it runs and draws on
/// the original stdout; dropping this restores both.
struct QuietStdio {
    out: libc::c_int,
    err: libc::c_int,
}

impl QuietStdio {
    /// Silences fds 1 and 2; returns the guard and a handle on the original stdout.
    fn start() -> io::Result<(Self, std::fs::File)> {
        use std::os::fd::{AsRawFd, FromRawFd};
        io::Write::flush(&mut io::stdout())?;
        let null = std::fs::OpenOptions::new().write(true).open("/dev/null")?;
        // SAFETY: plain fd duplication; each new fd is owned by the guard or the File.
        unsafe {
            let (out, err, tty) = (libc::dup(1), libc::dup(2), libc::dup(1));
            if out < 0 || err < 0 || tty < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::dup2(null.as_raw_fd(), 1);
            libc::dup2(null.as_raw_fd(), 2);
            Ok((QuietStdio { out, err }, std::fs::File::from_raw_fd(tty)))
        }
    }
}

impl Drop for QuietStdio {
    fn drop(&mut self) {
        // SAFETY: restores the fds saved in `start` and closes the saved copies.
        unsafe {
            libc::dup2(self.out, 1);
            libc::dup2(self.err, 2);
            libc::close(self.out);
            libc::close(self.err);
        }
    }
}

/// Go's `-tui -standalone`: the server runs in this process with a local management
/// password (`tui-<pid>-<nanos>` unless -password is set), its log lines feed the logs
/// tab, and it stops after the TUI quits.
async fn standalone_tui(
    config: Config,
    config_path: PathBuf,
    password: String,
    local_model: bool,
    home_config: Option<cliproxy_internal::home::HomeConfig>,
) {
    let hook = cliproxy_internal::gateway::logging::capture(2000);
    let (quiet, out): (Option<QuietStdio>, Box<dyn io::Write + Send>) = match QuietStdio::start() {
        Ok((guard, tty)) => (Some(guard), Box::new(tty)),
        Err(_) => (None, Box::new(io::stdout())),
    };
    let password = if password.is_empty() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("tui-{}-{nanos}", std::process::id())
    } else {
        password
    };
    let (stop, stopped) = tokio::sync::mpsc::unbounded_channel::<()>();
    let (listening, listener) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        config,
        config_path,
        password.clone(),
        local_model,
        home_config,
        stopped,
        Some(listening),
    ));
    // No listener means serve failed; its error is logged below.
    let base = match listener.await {
        Ok(listener) => standalone_base_url(listener),
        Err(_) => Err("embedded server is not ready".to_owned()),
    };
    let result = match &base {
        Ok(base) if tui::wait_ready(base, &password).await => {
            let base = base.clone();
            let run = tokio::task::spawn_blocking(move || tui::run(&base, &password, Some(hook), out)).await;
            run.map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
        }
        Ok(_) => Err("embedded server is not ready".to_owned()),
        Err(e) => Err(e.clone()),
    };
    // Restores stdout and stderr.
    drop(quiet);
    cliproxy_internal::gateway::logging::release();
    if let Err(e) = result {
        eprintln!("TUI error: {e}");
    }
    let _ = stop.send(());
    if let Ok(Err(e)) = server.await {
        tracing::error!("{e:#}");
    }
}

/// What a command flag did.
enum Ran {
    /// No command flag is set.
    Nothing,
    /// A login, import or `-siwc-bind` ran.
    Ran,
}

/// The login or import flag of a removed provider (issue #49), with that provider.
fn removed_command(args: &Args) -> Option<(&'static str, &'static str)> {
    [
        (!args.vertex_import.is_empty(), "vertex", "-vertex-import"),
        (args.antigravity_login, "antigravity", "-antigravity-login"),
        (args.kimi_login, "kimi", "-kimi-login"),
        (args.kimi_ai_login, "kimi-ai", "-kimi-ai-login"),
        (args.devin_login, "devin", "-devin-login"),
    ]
    .into_iter()
    .find_map(|(set, provider, flag)| set.then_some((provider, flag)))
}

/// Go's command modes, in Go's order. A removed provider's flag fails with its
/// migration guidance and changes nothing.
async fn command(args: &Args, config: &Config) -> anyhow::Result<Ran> {
    if let Some((provider, flag)) = removed_command(args) {
        anyhow::bail!(cliproxy_internal::removed::operation_error(provider, flag));
    }
    if !args.siwc_bind.is_empty() {
        // Go DoSIWCBind: failures are reported and the command still exits normally,
        // except a busy callback port (ErrPortInUse's code 13).
        let options = cliproxy_internal::providers::codex_oauth::LoginOptions {
            no_browser: args.no_browser,
            callback_port: args.oauth_callback_port,
        };
        match cliproxy_internal::providers::codex_siwc_bind::bind(config, &args.siwc_bind, &options).await {
            Ok(path) => {
                println!("SIWC credentials bound and saved to {}", path.display());
                println!("Sign in with ChatGPT authentication successful!");
                return Ok(Ran::Ran);
            }
            Err(cliproxy_internal::providers::codex_siwc_bind::BindError::Log(line)) => tracing::error!("{line}"),
            Err(cliproxy_internal::providers::codex_siwc_bind::BindError::Print(line)) => println!("{line}"),
            Err(cliproxy_internal::providers::codex_siwc_bind::BindError::PortInUse) => {
                tracing::error!(
                    "The required port is already in use. Please close any applications using port 3000 and try again."
                );
                std::process::exit(13);
            }
        }
        return Ok(Ran::Ran);
    }
    if args.codex_login || args.codex_device_login {
        let options = cliproxy_internal::providers::codex_oauth::LoginOptions {
            no_browser: args.no_browser,
            callback_port: match args.oauth_callback_port {
                0 => cliproxy_internal::providers::codex_oauth::DEFAULT_CALLBACK_PORT,
                port => port,
            },
        };
        let path = if args.codex_login {
            cliproxy_internal::providers::codex_oauth::login(&config.auth_dir, &options).await?
        } else {
            cliproxy_internal::providers::codex_oauth::device_login(&config.auth_dir, &options).await?
        };
        println!("Authentication saved to {}", path.display());
        println!("Codex authentication successful!");
        return Ok(Ran::Ran);
    }
    if args.claude_login {
        let options = cliproxy_internal::providers::claude_login::LoginOptions {
            no_browser: args.no_browser,
            callback_port: match args.oauth_callback_port {
                0 => cliproxy_internal::providers::claude_login::DEFAULT_CALLBACK_PORT,
                port => port,
            },
        };
        if let Err(error) = cliproxy_internal::providers::claude_login::login(&config.auth_dir, &options).await {
            let message = String::from_utf8_lossy(&error.body).into_owned();
            // DoClaudeLogin: a busy callback port exits with ErrPortInUse's code 13.
            if message.starts_with(cliproxy_internal::providers::claude_login::PORT_IN_USE) {
                tracing::error!(
                    "The required port is already in use. Please close any applications using port 3000 and try again."
                );
                std::process::exit(13);
            }
            println!("Claude authentication failed: {message}");
        }
        return Ok(Ran::Ran);
    }
    if args.xai_login {
        // Go DoXAILogin: a failure is logged and the command still exits normally.
        if let Err(error) = cliproxy_internal::providers::xai_auth::login(config, args.no_browser).await {
            tracing::error!("xAI authentication failed: {}", String::from_utf8_lossy(&error.body));
        }
        return Ok(Ran::Ran);
    }
    if args.meta_login {
        cliproxy_internal::providers::meta_auth::login(config, args.no_browser).await?;
        return Ok(Ran::Ran);
    }
    Ok(Ran::Nothing)
}

/// The standalone TUI's server address: the bound one, or loopback for a wildcard bind.
/// The local password works only from loopback, so other hosts are refused, and so is
/// TLS, which would need the server certificate to be trusted for that address.
fn standalone_base_url((addr, tls): (SocketAddr, bool)) -> Result<String, String> {
    if tls {
        return Err("the standalone TUI does not support server.tls; turn it off or run the TUI as a client".into());
    }
    let ip = match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip if ip.is_loopback() => ip,
        ip => {
            return Err(format!(
                "the standalone TUI needs a loopback or wildcard host, not {ip}; run the TUI as a client"
            ));
        }
    };
    Ok(format!("http://{}", SocketAddr::new(ip, addr.port())))
}

/// Whether `dir` is there; an error when it cannot serve as the auth directory.
fn auth_dir_exists(dir: &Path) -> anyhow::Result<bool> {
    match std::fs::metadata(dir) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => anyhow::bail!("cliproxy: auth path exists but is not a directory: {}", dir.display()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cliproxy: error checking auth directory {}", dir.display())),
    }
}

/// Go `Service.ensureAuthDir`.
fn ensure_auth_dir(dir: &Path) -> anyhow::Result<()> {
    if auth_dir_exists(dir)? {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o755);
    builder
        .create(dir)
        .with_context(|| format!("cliproxy: failed to create auth directory {}", dir.display()))?;
    tracing::info!("created missing auth directory: {}", dir.display());
    Ok(())
}

/// The served routes. In Home mode the config comes from Home and every management
/// route answers 404 (Go `managementAvailable`), so the Management API is not mounted.
fn app(
    rt: &Arc<Runtime>,
    management: &Arc<cliproxy_internal::gateway::management::Management>,
    home: bool,
) -> axum::Router {
    let app = if home {
        cliproxy_internal::gateway::router(rt.clone()).layer(axum::middleware::from_fn_with_state(
            rt.clone(),
            cliproxy_internal::gateway::remote::gate,
        ))
    } else {
        let app = cliproxy_internal::gateway::app(
            rt.clone(),
            cliproxy_internal::gateway::management::router(management.clone()),
        );
        cliproxy_internal::gateway::safe_mode::router(rt, app)
    };
    // Go applies its CORS middleware to every route, not only management.
    let app = app.layer(axum::middleware::from_fn_with_state(
        rt.clone(),
        cliproxy_internal::gateway::management::cors,
    ));
    let app = cliproxy_internal::gateway::request_logging::router(management, app);
    let app = cliproxy_internal::gateway::body_limit::layer(rt, app);
    cliproxy_internal::gateway::observability::router(rt, app)
}

/// `stop`'s first message, or its senders all dropping, stops the server; a second message
/// during a shutdown drain closes what still runs. `listening` (standalone TUI only)
/// receives the bound address and whether TLS is on.
#[allow(clippy::too_many_arguments)]
async fn serve(
    config: Config,
    config_path: PathBuf,
    password: String,
    local_model: bool,
    home_config: Option<cliproxy_internal::home::HomeConfig>,
    mut stop: tokio::sync::mpsc::UnboundedReceiver<()>,
    listening: Option<tokio::sync::oneshot::Sender<(SocketAddr, bool)>>,
) -> anyhow::Result<()> {
    if config.api_keys.is_empty() && home_config.is_none() {
        if config.allow_open_access() {
            tracing::warn!(
                "access.api-keys is empty and access.allow-open-access is on: the proxy API is open to anyone who can reach it"
            );
        } else {
            tracing::warn!(
                "access.api-keys is empty: the proxy API accepts requests from this machine only, and none from websites"
            );
        }
    }
    // Go `ensureAuthDir`: outside Home mode a missing auth-dir is created, so the
    // watcher has a folder to watch for the first login.
    if home_config.is_none() {
        ensure_auth_dir(&config.auth_dir)?;
    }
    // Auth-dir files and config API keys, synthesized as Go's watcher does. Home mode
    // runs on credentials Home dispatches per request.
    let (credentials, read) = match home_config {
        Some(_) => Default::default(),
        None => {
            let scan = cliproxy_internal::config::credentials::scan_auth_dir(&config);
            let mut all = scan.credentials;
            all.extend(cliproxy_internal::config::credentials::from_config(&config));
            (all, scan.read)
        }
    };
    tracing::info!(credentials = credentials.len(), "credentials loaded");
    let listener =
        bind(&config.host, config.port).with_context(|| format!("binding {}:{}", config.host, config.port))?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    // Go `Server.Start`: TLS is validated after the listener is open.
    let tls = cliproxy_internal::gateway::listener::tls_acceptor(&config)?;
    tracing::info!(addr = %listener.local_addr()?, tls = tls.is_some(), "listening");
    let standalone = listening.is_some();
    if let Some(listening) = listening {
        let _ = listening.send((listener.local_addr()?, tls.is_some()));
    }
    let executors = Executors {
        claude: ClaudeExecutor::new(DEFAULT_BASE_URL)?,
        codex: cliproxy_internal::providers::codex::CodexExecutor::new()?,
        meta: Default::default(),
        xai: Default::default(),
    };
    let rt = Arc::new(Runtime::new(config, credentials, executors));
    // What each file credential was loaded from, so a management save keeps the saved
    // document of a credential whose file has not changed.
    rt.store().note_loaded(&read);
    rt.set_local_model(local_model);
    // The history store: request history and server log events for the dashboard. Home
    // mode has no dashboard. A store that fails to open leaves the proxy serving.
    if home_config.is_none() {
        let settings = cliproxy_internal::storage::HistorySettings::from_config(&rt.config())?;
        match settings.open().await {
            Ok(Some(history)) => {
                tracing::info!(
                    backend = history.backend(),
                    retention_days = settings.retention_days,
                    "history store opened"
                );
                let recorder = cliproxy_internal::runtime::history::Recorder::start(history, settings.retention_days);
                cliproxy_internal::gateway::logging::add_hook(recorder.log_hook());
                rt.usage_queue().set_history(recorder);
            }
            Ok(None) => tracing::info!("history store disabled (storage.backend: none)"),
            Err(e) => tracing::error!("history store unavailable, recording nothing: {e:#}"),
        }
    }
    // Go `misc.StartAntigravityVersionUpdater` and `startModelCatalogUpdaters`.
    cliproxy_internal::gateway::model_updater::start(&rt, home_config.is_some());
    let home = home_config.map(|home_config| {
        let dispatcher = Arc::new(home::Dispatcher::new(&rt));
        rt.set_remote_dispatch(Some(dispatcher.clone()));
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = home::spawn_subscriber(home_config, rt.clone(), dispatcher, shutdown.clone());
        (shutdown, task)
    });
    rt.start_auto_refresh();
    let options = cliproxy_internal::gateway::management::Options {
        local_password: password,
        standalone,
        ..Default::default()
    };
    let management = cliproxy_internal::gateway::management::Management::with_options(rt.clone(), config_path, options);
    if home.is_some() {
        // Go enables the usage queue in Home mode whatever the management secret
        // (`redisqueue.SetEnabled(... || cfg.Home.Enabled)`); the forwarder drains it.
        rt.usage_queue().configure(true, &rt.config());
    }
    let pprof = cliproxy_internal::gateway::pprof::Server::start(&rt);
    // Home mode: the config comes from Home, and management answers 404 (Go
    // `managementAvailable`).
    let _watcher = home
        .is_none()
        .then(|| cliproxy_internal::gateway::watching::start(&management));
    let advertiser = {
        let rt = rt.clone();
        // The served transport decides `tls=`: HTTPS exactly when server.tls loaded.
        let published = rt.subscribe_config();
        discovery::advertise::Advertiser::spawn(move || rt.config(), published, tls.is_some())
    };
    let app = app(&rt, &management, home.is_some());
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    let app = heap_trim::layer(app);
    // Go's listener also serves the Redis protocol (usage queue) to management clients;
    // in Home mode it answers "ERR redis usage output disabled in home mode".
    let drain = cliproxy_internal::gateway::listener::Drain::default();
    let mut server = Box::pin(cliproxy_internal::gateway::listener::serve_with_resp(
        listener,
        app,
        tls,
        Some(management),
        drain.clone(),
    ));
    let mut home = home;
    // Go `cancelServiceRun`: a Home subscriber that stops on its own (an unsafe drain or
    // an unsettled dispatch) stops the service; executions it could not drain end with
    // the process instead of running on unaccounted.
    let home_stopped = async {
        match home.as_mut() {
            Some((_, task)) => {
                let _ = task.await;
            }
            None => std::future::pending::<()>().await,
        }
    };
    let mut home_failed = false;
    let mut server_done = false;
    let served = tokio::select! {
        r = &mut server => {
            server_done = true;
            r.map_err(anyhow::Error::from)
        },
        _ = stop.recv() => Ok(()),
        _ = home_stopped => {
            home_failed = true;
            Err(anyhow::anyhow!("home subscriber stopped; shutting down"))
        }
    };
    // Go 73b86c7f `server.shutdown-timeout`, read now as Go reads its live config at
    // Stop: running work may finish within this budget once the listener closes.
    // Standalone only. In Home mode, Home's own drain settles its executions while the
    // server still serves, and the server then closes at once as before, so nothing
    // runs on that Home could no longer account for.
    let budget = cliproxy_internal::gateway::listener::shutdown_timeout(&rt.config());
    if budget.is_some() && home.is_some() {
        tracing::info!("server.shutdown-timeout does not apply in Home mode; closing at once after Home settles");
    }
    let budget = budget.filter(|_| home.is_none());
    if let Some(budget) = budget {
        // A second stop message, during the cleanup below too.
        let interrupted = async {
            if stop.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        };
        // Server.Stop with a budget (http.Server.Shutdown): the listener stops accepting
        // at once, and running work drains while pprof and discovery stop.
        drop(server);
        tracing::info!(
            "shutdown: letting running requests finish for up to {}s",
            budget.as_secs()
        );
        let draining = async {
            tokio::select! {
                drained = drain.drain(budget) => Some(drained),
                // A second signal closes everything now, without waiting for the cleanup.
                () = interrupted => {
                    drain.close().await;
                    None
                }
            }
        };
        let cleanup = async {
            pprof.shutdown().await;
            advertiser.shutdown().await;
        };
        let (drained, ()) = tokio::join!(draining, cleanup);
        match drained {
            Some(cliproxy_internal::gateway::listener::Drained::Finished) => {
                tracing::info!("shutdown: running requests finished");
            }
            Some(cliproxy_internal::gateway::listener::Drained::Closed { open }) => {
                tracing::warn!(
                    "shutdown: {}s passed; closing {open} connections still running",
                    budget.as_secs()
                );
            }
            None => tracing::warn!("shutdown: second signal; closed running requests"),
        }
        // A Codex refresh holding a credential file's lock writes its tokens first; after
        // the drain, since a request it let finish may still have needed a refresh.
        rt.shutdown_codex_refreshes().await;
    } else {
        // Go v8.0.35 stops Home, pprof, discovery, then the API server. Keep serving
        // API requests while Home drains and flushes releases and pprof drains.
        let cleanup = async {
            if let Some((shutdown, task)) = home
                && !home_failed
            {
                shutdown.cancel();
                let _ = task.await;
            }
            pprof.shutdown().await;
            advertiser.shutdown().await;
            // A Codex refresh holding a credential file's lock writes its tokens first.
            rt.shutdown_codex_refreshes().await;
        };
        tokio::pin!(cleanup);
        if server_done {
            cleanup.await;
        } else {
            tokio::select! {
                _ = &mut cleanup => {},
                _ = &mut server => cleanup.await,
            }
        }
        // Server.Stop closes the HTTP server without draining (http.Server.Close).
        drop(server);
    }
    // What the history recorder accepted is written before the process exits.
    if let Some(history) = rt.usage_queue().history()
        && !history.flush(std::time::Duration::from_secs(5)).await
    {
        tracing::warn!("history store: entries still queued at shutdown were not written");
    }
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `worker-threads` from the config file; anything but a positive number, or no
    /// file, falls back to min(CPUs, 2). (`TOKIO_WORKER_THREADS` is not set in tests.)
    #[test]
    fn worker_threads_come_from_the_config_file() {
        let dir = std::env::temp_dir().join(format!("cliproxy-workers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        let default = std::thread::available_parallelism().map_or(1, |n| n.get().min(2));
        std::fs::write(&path, "port: 1\nworker-threads: 5\n").unwrap();
        assert_eq!(worker_threads(Some(&path)), 5);
        for text in [
            "worker-threads: 0\n",
            "worker-threads: -3\n",
            "worker-threads: many\n",
            ": not yaml [",
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(worker_threads(Some(&path)), default, "{text:?}");
        }
        assert_eq!(worker_threads(Some(&dir.join("missing.yaml"))), default);
        assert_eq!(worker_threads(None), default);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn management_url_uses_flag_then_configuration_then_local_port() {
        for (flag, configured, port, expected) in [
            (
                " https://flag.example/base ",
                "https://config.example",
                99,
                "https://flag.example/base",
            ),
            (
                "",
                " http://configured.example/path ",
                99,
                "http://configured.example/path",
            ),
            (" ", " ", 0, "http://127.0.0.1:8317"),
            ("", "", -1, "http://127.0.0.1:8317"),
            ("", "", 9000, "http://127.0.0.1:9000"),
            ("https://[::1]:8443", "", 9000, "https://[::1]:8443"),
        ] {
            assert_eq!(management_base_url(flag, configured, port), expected);
        }
        let config =
            Config::parse("config-version: 8\nmanagement:\n base-url: ' http://configured.example '\n").unwrap();
        assert_eq!(resolve_management_base_url("", &config), "http://configured.example");
    }
    #[test]
    fn discover_mode_prescan_respects_boolean_values_operands_and_value_flags() {
        for flag in ["discover", "discover-json"] {
            let scan = |args: &[&str]| {
                argv_enables_bool_flag(
                    &args.iter().map(|s| s.replace("discover", flag)).collect::<Vec<_>>(),
                    flag,
                )
            };
            for args in [
                &["-discover"][..],
                &["--discover"],
                &["--discover=true"],
                &["-discover=1"],
            ] {
                assert!(scan(args), "{flag}: {args:?}");
            }
            for args in [
                &["-discover=false"][..],
                &["--discover=0"],
                &["--", "-discover"],
                &["operand", "-discover"],
                &["-config", "-discover"],
            ] {
                assert!(!scan(args), "{flag}: {args:?}");
            }
        }
    }
    /// A flag the binary does not define may be boolean, so a discover flag after it
    /// still selects discover mode for the pre-parse scan (the full parse then refuses
    /// the undefined flag). Built-in flags that take a value keep consuming it as Go does.
    #[test]
    fn an_undefined_flag_before_discover_keeps_discover_mode() {
        let argv = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(argv_enables_bool_flag(
            &argv(&["-plugin-verbose", "-discover"]),
            "discover"
        ));
        assert!(argv_enables_bool_flag(
            &argv(&["--plugin-verbose", "--discover-json"]),
            "discover-json"
        ));
        assert!(argv_enables_bool_flag(
            &argv(&["-plugin-verbose", "-discover=true"]),
            "discover"
        ));
        // An undefined flag still takes an ordinary value.
        assert!(argv_enables_bool_flag(
            &argv(&["-plugin-mode", "fast", "-discover"]),
            "discover"
        ));
        assert!(!argv_enables_bool_flag(
            &argv(&["-plugin-mode", "x", "fast", "-discover"]),
            "discover"
        ));
        // A built-in value flag consumes the next token, as in Go.
        assert!(!argv_enables_bool_flag(&argv(&["-config", "-discover"]), "discover"));
        assert!(!argv_enables_bool_flag(
            &argv(&["-password", "--discover-json"]),
            "discover-json"
        ));
    }

    /// Native plugins are removed: a flag a plugin used to declare is an unknown flag,
    /// refused by the parse, in discover mode too.
    #[test]
    fn a_former_plugin_flag_is_refused() {
        let parse = |a: &[&str]| {
            let raw: Vec<String> = std::iter::once("cliproxy")
                .chain(a.iter().copied())
                .map(str::to_owned)
                .collect();
            let flags = go_flags(&Args::command(), raw)?;
            Args::try_parse_from(flags).map_err(|e| e.to_string())
        };
        for argv in [
            &["-plugin-verbose"][..],
            &["--plugin-mode", "fast"],
            &["-plugin-verbose", "-discover"],
        ] {
            let Err(error) = parse(argv) else {
                panic!("{argv:?}: an undefined flag fails the parse");
            };
            assert!(error.contains("plugin-"), "{argv:?}: {error}");
        }
    }

    #[test]
    fn operator_flags_accept_single_and_double_dash_forms() {
        let argv = |a: &[&str]| {
            go_flags(
                &Args::command(),
                std::iter::once("cliproxy").chain(a.iter().copied()).map(String::from),
            )
            .unwrap()
        };
        let args = Args::try_parse_from(argv(&[
            "-discover",
            "-discover-timeout",
            "-2",
            "--discover-json",
            "-discover-service-type=_x._tcp",
            "-discover-include",
            "eth0,en0",
            "-discover-include=wl*",
            "-discover-exclude",
            "docker0",
            "-vertex-import",
            "k.json",
            "-vertex-import-prefix",
            "p",
            "-siwc-bind",
            "codex-a.json",
            "-home-jwt",
            "j",
            "-home-disable-cluster-discovery",
            "-tui",
            "-standalone",
            "-management-base-url",
            "https://x",
            "-local-model",
            "-antigravity-login",
            "-devin-login",
            "-config",
            "c.yaml",
            "-password",
            "pw",
        ]))
        .unwrap();
        assert!(args.discover && args.discover_json && args.tui && args.standalone && args.local_model);
        assert!(args.antigravity_login && args.devin_login && args.home_disable_cluster_discovery);
        assert_eq!(args.discover_timeout, -2);
        assert_eq!(csv_flags(&args.discover_include), ["eth0", "en0", "wl*"]);
        assert_eq!(args.management_base_url, "https://x");
        assert_eq!(args.siwc_bind, "codex-a.json");
        let sub = |a: &[&str]| {
            DiscoverArgs::try_parse_from(
                go_flags(
                    &DiscoverArgs::command(),
                    std::iter::once("discover").chain(a.iter().copied()).map(String::from),
                )
                .unwrap(),
            )
        };
        let parsed = sub(&[
            "-timeout", "5", "-json", "-include", "a,b", "-include", "a", "-config", "x.yaml",
        ])
        .unwrap();
        assert_eq!(
            (parsed.timeout, parsed.json, csv_flags(&parsed.include)),
            (5, true, vec!["a".into(), "b".into(), "a".into()])
        );
        // Go flag rules that plain clap rejects.
        let parsed = sub(&[
            "--json=true",
            "-timeout",
            "2",
            "-timeout",
            "-10",
            "-config",
            "-local.yaml",
        ])
        .unwrap();
        assert_eq!(
            (parsed.json, parsed.timeout, parsed.config.as_str()),
            (true, -10, "-local.yaml")
        );
        assert!(!sub(&["--json=false"]).unwrap().json);
        assert!(!sub(&["-json", "-json=0"]).unwrap().json);
        assert_eq!(sub(&["-timeout=0x10"]).unwrap().timeout, 16);
        // Parsing stops at the first operand; Go ignores the rest.
        let parsed = sub(&["-json", "extra", "-timeout", "9"]).unwrap();
        assert_eq!((parsed.json, parsed.timeout), (true, 3));
        assert!(sub(&["-json=maybe"]).is_err());
        assert!(sub(&["-nope"]).is_err());
        assert!(sub(&["-timeout"]).is_err());
        assert!(sub(&["-timeout", "1.5"]).is_err());
        assert!(sub(&["---x"]).is_err());
    }

    #[test]
    fn prescan_reads_every_spelling() {
        // The same table for each prescanned flag, written for -working-dir.
        for flag in ["working-dir", "log-file"] {
            let scan = |a: &[&str]| {
                let args: Vec<String> = a.iter().map(|s| s.replace("working-dir", flag)).collect();
                prescan_value(&args, flag)
            };
            for spelling in [
                &["-working-dir", "d"][..],
                &["--working-dir", "d"],
                &["-working-dir=d"],
                &["--working-dir=d"],
                &["-tui", "-config", "c.yaml", "--working-dir", "d", "-local-model"],
                &["-working-dir", "x", "-working-dir=d"],
                // An undefined flag with a value, or a boolean one before a flag.
                &["-plugin-mode", "fast", "-working-dir", "d"],
                &["-plugin-verbose", "-working-dir", "d"],
            ] {
                assert_eq!(scan(spelling).as_deref(), Some("d"), "{flag}: {spelling:?}");
            }
            // The value may start with a dash, as for every Go value flag.
            assert_eq!(scan(&["-working-dir", "-d"]).as_deref(), Some("-d"), "{flag}");
            assert_eq!(scan(&["-working-dir="]).as_deref(), Some(""), "{flag}");
            // Values of other flags, operands, `--` and a missing value are not it.
            assert_eq!(scan(&["-config", "-working-dir", "x"]), None, "{flag}");
            assert_eq!(scan(&["-password", "--working-dir=x"]), None, "{flag}");
            assert_eq!(scan(&["run", "-working-dir", "x"]), None, "{flag}");
            assert_eq!(scan(&["--", "-working-dir", "x"]), None, "{flag}");
            assert_eq!(scan(&["-working-dir"]), None, "{flag}");
            assert_eq!(scan(&["discover", "-working-dir", "x"]), None, "{flag}");
        }
        let args = ["-working-dir", "-log-file", "l"].map(str::to_owned);
        assert_eq!(prescan_value(&args, "log-file"), None);
        // The full parse agrees.
        let raw = ["cliproxy", "-tui", "--working-dir=d", "-log-file", "l"].map(str::to_owned);
        let cmd = Args::command();
        let matches = cmd.clone().get_matches_from(go_flags(&cmd, raw.clone()).unwrap());
        let args = Args::from_arg_matches(&matches).unwrap();
        assert_eq!(args.working_dir.as_deref(), Some(Path::new("d")));
        assert_eq!(args.log_file.as_deref(), Some(Path::new("l")));
        assert_eq!(prescan_value(&raw[1..], "working-dir").as_deref(), Some("d"));
        assert_eq!(prescan_value(&raw[1..], "log-file").as_deref(), Some("l"));
    }

    #[test]
    fn numeric_cli_arguments_accept_saved_spellings_and_refuse_out_of_range_values() {
        let parse = |value: &str| {
            let raw = ["discover", "-timeout", value].map(str::to_owned);
            let flags = go_flags(&DiscoverArgs::command(), raw)?;
            DiscoverArgs::try_parse_from(flags).map_err(|error| error.to_string())
        };
        for (input, expected) in [
            ("3", 3),
            ("-10", -10),
            ("+7", 7),
            ("0x1f", 31),
            ("010", 8),
            ("0b101", 5),
            ("0o17", 15),
            ("-9223372036854775808", i64::MIN),
        ] {
            assert_eq!(parse(input).unwrap().timeout, expected, "{input}");
        }
        for input in ["", "9223372036854775808", "1.5", "not-a-number"] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
    #[test]
    fn standalone_url_follows_the_listener() {
        let url = |addr: &str, tls| standalone_base_url((addr.parse().unwrap(), tls));
        assert_eq!(url("127.0.0.1:4100", false).unwrap(), "http://127.0.0.1:4100");
        assert_eq!(url("0.0.0.0:4101", false).unwrap(), "http://127.0.0.1:4101");
        assert_eq!(url("[::]:4102", false).unwrap(), "http://[::1]:4102");
        assert_eq!(url("[::1]:4103", false).unwrap(), "http://[::1]:4103");
        assert!(url("192.0.2.7:4104", false).unwrap_err().contains("192.0.2.7"));
        assert!(url("127.0.0.1:4105", true).unwrap_err().contains("server.tls"));
    }

    /// `-tui -standalone` with no management key anywhere and `port: 0`: the TUI finds
    /// the ephemeral port and signs in with the generated password.
    #[tokio::test]
    async fn standalone_server_starts_without_any_secret() {
        let dir = std::env::temp_dir().join(format!("cpa-standalone-{}", std::process::id()));
        let auth = dir.join("auth");
        std::fs::create_dir_all(&auth).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            format!("host: 127.0.0.1\nport: 0\nauth-dir: '{}'\n", auth.display()),
        )
        .unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.management.secret_key.is_empty());
        let (stop, stopped) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (listening, listener) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(
            config,
            path,
            "fake-tui-password".into(),
            true,
            None,
            stopped,
            Some(listening),
        ));
        let base = standalone_base_url(listener.await.unwrap()).unwrap();
        assert_ne!(base, "http://127.0.0.1:0");
        assert!(tui::wait_ready(&base, "fake-tui-password").await);
        let _ = stop.send(());
        server.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shutdown sequence with and without `server.shutdown-timeout`. With it, the
    /// drain closes an idle Responses WebSocket with 1012 (service restart) before
    /// `serve` returns. Without it (the default), `serve` returns without touching the
    /// socket, as before.
    #[tokio::test]
    async fn shutdown_drains_only_with_a_timeout() {
        use futures_util::StreamExt;
        for (timeout, drained) in [(5, true), (0, false)] {
            let dir = std::env::temp_dir().join(format!("cpa-drain-{timeout}-{}", std::process::id()));
            let auth = dir.join("auth");
            std::fs::create_dir_all(&auth).unwrap();
            let path = dir.join("config.yaml");
            std::fs::write(
                &path,
                format!(
                    "host: 127.0.0.1\nport: 0\nauth-dir: '{}'\nserver:\n  shutdown-timeout: {timeout}\n",
                    auth.display()
                ),
            )
            .unwrap();
            let config = Config::load(&path).unwrap();
            let (stop, stopped) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (listening, listener) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(serve(
                config,
                path,
                "fake-tui-password".into(),
                true,
                None,
                stopped,
                Some(listening),
            ));
            let (addr, _) = listener.await.unwrap();
            // No client key: loopback clients are admitted.
            let mut socket = wreq::Client::new()
                .websocket(format!("ws://{addr}/v1/responses"))
                .send()
                .await
                .unwrap()
                .into_websocket()
                .await
                .unwrap();
            let _ = stop.send(());
            tokio::time::timeout(std::time::Duration::from_secs(20), server)
                .await
                .expect("serve returns")
                .unwrap()
                .unwrap();
            let next = tokio::time::timeout(std::time::Duration::from_millis(500), socket.next()).await;
            match next {
                Ok(Some(Ok(wreq::ws::message::Message::Close(Some(frame))))) => {
                    assert!(drained, "closed without a drain");
                    assert_eq!(u16::from(frame.code), 1012);
                }
                Err(_) => assert!(!drained, "the drain left the socket open"),
                other => panic!("{timeout}: {other:?}"),
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Go `TestSIWCManagementRouteAccessControl`: the v8 SIWC bind route answers its
    /// own validation once authorized, 401 without the key, and 404 when management is
    /// disabled or the node runs in Home mode. The session-affinity release route (#254)
    /// follows the same rules.
    #[tokio::test]
    async fn siwc_bind_route_follows_management_availability() {
        use tower::ServiceExt as _;
        let dir = std::env::temp_dir().join(format!("cpa-siwc-route-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, format!("auth-dir: '{}'\n", dir.join("auth").display())).unwrap();
        let config = Config::load(&path).unwrap();
        let routes = [
            (
                "POST",
                "/v8/management/oauth/siwc/bind",
                &br#"{"error":"name is required"}"#[..],
            ),
            (
                "DELETE",
                "/v8/management/routing/session-affinity",
                &br#"{"error":"session_id, auth_index, or name is required"}"#[..],
            ),
        ];
        for ((name, enabled, home, authorized, want), (method, route, invalid)) in [
            ("authorized invalid target", true, false, true, 400),
            ("missing management key", true, false, false, 401),
            ("management disabled", false, false, true, 404),
            ("home disabled local API", true, true, true, 404),
        ]
        .into_iter()
        .flat_map(|case| routes.map(|route| (case, route)))
        {
            let executors = Executors {
                claude: ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
                codex: Default::default(),
                meta: Default::default(),
                xai: Default::default(),
            };
            let rt = Arc::new(cliproxy_internal::gateway::testing::runtime(
                config.clone(),
                Vec::new(),
                executors,
            ));
            let options = cliproxy_internal::gateway::management::Options {
                // MANAGEMENT_PASSWORD; with no config secret it alone decides availability.
                management_password: Some(if enabled {
                    "fake-management-only".into()
                } else {
                    String::new()
                }),
                // Keeps the log-folder probe out of the working directory.
                log_dir: Some(dir.join("logs")),
                ..Default::default()
            };
            let management =
                cliproxy_internal::gateway::management::Management::with_options(rt.clone(), path.clone(), options);
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(route)
                .header("content-type", "application/json")
                .extension(axum::extract::ConnectInfo(SocketAddr::from((
                    Ipv4Addr::LOCALHOST,
                    1234,
                ))));
            if authorized {
                request = request.header("authorization", "Bearer fake-management-only");
            }
            let response = app(&rt, &management, home)
                .oneshot(request.body(axum::body::Body::from("{}")).unwrap())
                .await
                .unwrap();
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert_eq!(status, want, "{name} {route}: {}", String::from_utf8_lossy(&body));
            match want {
                400 => assert_eq!(&body[..], invalid, "{name} {route}"),
                // gin `AbortWithStatus`: no body.
                404 => assert!(body.is_empty(), "{name} {route}: {}", String::from_utf8_lossy(&body)),
                _ => {}
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cloud_mode_treats_missing_empty_and_broken_files_as_empty_config() {
        let dir = std::env::temp_dir().join(format!("cpa-cloud-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.yaml");
        assert_eq!(load_config(&missing, true).unwrap().port, 0);
        assert!(load_config(&missing, false).is_err());
        assert_eq!(load_config(&dir, true).unwrap().port, 0, "a directory is standby too");
        for text in ["port: [\n", "port: wrong\n", "- a\n- b\n"] {
            let broken = dir.join("broken.yaml");
            std::fs::write(&broken, text).unwrap();
            assert_eq!(load_config(&broken, true).unwrap().port, 0, "{text}");
            assert!(load_config(&broken, false).is_err(), "{text}");
        }
        let good = dir.join("good.yaml");
        std::fs::write(&good, "port: 9\n").unwrap();
        let cfg = load_config(&good, true).unwrap();
        assert!(cloud_config_present(&good, &cfg));
        assert!(!cloud_config_present(&missing, &Config::parse("").unwrap()));
        assert!(!cloud_config_present(&dir, &Config::parse("").unwrap()));
        let _ = std::fs::rename(
            &dir,
            std::env::temp_dir().join(format!("cpa-trash-cloud-{}", std::process::id())),
        );
    }

    #[tokio::test]
    async fn explicit_host_listener_is_nonblocking_for_tokio() {
        let listener = bind("127.0.0.1", 0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let client = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
        let (client, accepted) = tokio::join!(client, listener.accept());
        assert!(client.is_ok() && accepted.is_ok());
    }

    #[test]
    fn empty_host_is_dual_stack_and_port_in_use_is_an_error() {
        let listener = bind("", 0).unwrap();
        let port = listener.local_addr().unwrap().port();
        if listener.local_addr().unwrap().is_ipv6() {
            std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("IPv4 reaches the [::] listener");
            std::net::TcpStream::connect((Ipv6Addr::LOCALHOST, port)).expect("IPv6 reaches the [::] listener");
        }
        let err = bind("", port).unwrap_err();
        assert_eq!(
            err.kind(),
            io::ErrorKind::AddrInUse,
            "must not silently fall back to IPv4"
        );
    }
}
