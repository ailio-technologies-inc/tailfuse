//! tailfuse CLI: connect to multiple Tailscale tailnets at once.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use tailfuse_core::config::{self, Config, Profile, Tunnel};
use tailfuse_core::{daemon, license, router, sync, sysproxy, tunnels};
use tokio::sync::watch;

mod mcp;

#[derive(Parser)]
#[command(name = "tailfuse", version, about = "Connect to multiple Tailscale tailnets at once", long_about = None)]
struct Cli {
    /// Config file path (default ~/.config/tailfuse/config.yaml).
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Verbose logging.
    #[arg(long, global = true)]
    debug: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Write a starter config.
    Init,
    /// Start all profiles, the router, and tunnels (blocks until Ctrl-C).
    Up {
        /// Don't configure the system PAC (configure your browser manually).
        #[arg(long)]
        no_pac: bool,
    },
    /// Stop: clear the system PAC (embedded nodes exit with `up`).
    Down,
    /// Show profile and router status.
    Status,
    /// Show which profile owns a hostname.
    Test { hostname: String },
    /// Print proxy environment variables for shell use.
    Env,
    /// Run a command with tailfuse proxy env (curl, git, npm…).
    Run { command: Vec<String> },
    /// SSH to a host through the profile that owns it.
    Ssh { target: String, args: Vec<String> },
    /// Run any `tailscale` subcommand against a profile's node
    /// (e.g. `tailfuse ts work netcheck`, `tailfuse ts work lock status`).
    #[command(name = "ts")]
    Ts {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Taildrop: send or receive files (`file work cp ./a.txt host:`, `file work get .`).
    File {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Get a Let's Encrypt certificate for a node's MagicDNS name.
    Cert {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Tailnet lock (`lock work status`, `lock work sign …`).
    Lock {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Ping a tailnet device (shows direct vs relayed path).
    Ping {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Who is behind a tailnet IP.
    Whois {
        profile: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Print the PAC URL and serve it (manual browser setup).
    ServePac,
    /// Run an MCP server on stdio, for AI assistants (e.g. `claude mcp add tailfuse -- tailfuse mcp`).
    Mcp,
    /// Show a code to scan with Tailfuse on your phone, to set up the same tailnets there.
    Phone,
    /// ssh ProxyCommand backend (internal).
    #[command(hide = true)]
    DialProfile {
        profile: String,
        host: String,
        port: u16,
    },
    /// Manage tailnet profiles.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// Manage local TCP tunnels (db clients, RDP, SMB…).
    Tunnel {
        #[command(subcommand)]
        action: TunnelAction,
    },
    /// Manage your tailfuse license.
    License {
        #[command(subcommand)]
        action: LicenseAction,
    },
}

/// Run `tailscale [verb] args…` against one profile's node and exit with its code.
fn passthrough(profile: &str, verb: Option<&str>, args: Vec<String>) -> Result<()> {
    let cfg = config::load(&flag_config_path()?)?;
    if !cfg.profiles.contains_key(profile) {
        bail!("no such profile {profile:?}");
    }
    let full: Vec<String> = verb.map(String::from).into_iter().chain(args).collect();
    let code = daemon::tailscale_exec(profile, &full)?;
    std::process::exit(code);
}

#[derive(Subcommand)]
enum ProfileAction {
    /// List profiles and their suffixes.
    List,
    /// Add a profile.
    Add {
        name: String,
        /// Hostname suffix this profile owns (repeatable).
        #[arg(long = "suffix", required = true)]
        suffixes: Vec<String>,
        /// Accept subnet routes advertised in this tailnet.
        #[arg(long)]
        accept_routes: bool,
        /// Use this tailnet peer as an exit node (MagicDNS name).
        #[arg(long)]
        exit_node: Option<String>,
        /// Tailscale auth key for unattended login.
        #[arg(long)]
        auth_key: Option<String>,
        /// Ephemeral node (removed from tailnet on logout).
        #[arg(long)]
        ephemeral: bool,
        /// Name this node registers with.
        #[arg(long)]
        hostname: Option<String>,
        /// Subnet to route for the tailnet (repeatable).
        #[arg(long = "advertise-routes")]
        advertise_routes: Vec<String>,
        /// Offer this node as an exit node.
        #[arg(long)]
        advertise_exit_node: bool,
        /// Keep LAN access while using an exit node.
        #[arg(long)]
        exit_node_allow_lan_access: bool,
        /// Run the Tailscale SSH server (Linux only).
        #[arg(long)]
        ssh: bool,
        /// Block incoming connections from the tailnet.
        #[arg(long)]
        shields_up: bool,
        /// ACL tag to request with the auth key (repeatable, e.g. tag:server).
        #[arg(long = "advertise-tags")]
        advertise_tags: Vec<String>,
        /// Publish a service: [funnel:]PORT=TARGET, e.g. 443=3000 or funnel:443=http://localhost:3000 (repeatable).
        #[arg(long = "serve")]
        serve: Vec<String>,
    },
    /// Remove a profile (keeps tailnet node state on disk).
    Remove { name: String },
    /// Authenticate a profile with its tailnet (opens a browser).
    Login { name: String },
    /// Import the tailnet this machine's official Tailscale app is logged into
    /// as a new profile, and authenticate it (browser OAuth with a localhost
    /// callback — the node is ready when the command returns).
    Import { name: String },
}

#[derive(Subcommand)]
enum TunnelAction {
    /// List tunnels.
    List,
    /// Add a tunnel.
    Add {
        name: String,
        #[arg(long)]
        listen: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        profile: String,
    },
    /// Remove a tunnel.
    Remove { name: String },
}

#[derive(Subcommand)]
enum LicenseAction {
    /// Activate a license key.
    Activate { key: String },
    /// Show licensing status.
    Status,
}

fn load() -> Result<(Config, PathBuf)> {
    let path = flag_config_path()?;
    Ok((config::load(&path)?, path))
}

fn flag_config_path() -> Result<PathBuf> {
    Ok(cli_config_path().unwrap_or_else(config::default_config_path))
}

// Set once at startup from parsed args.
static CONFIG_PATH: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

fn cli_config_path() -> Option<PathBuf> {
    CONFIG_PATH.get().and_then(|p| p.clone())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _ = CONFIG_PATH.set(cli.config.clone());
    tracing_subscriber::fmt()
        .with_max_level(if cli.debug {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .with_target(false)
        .without_time()
        .init();

    match cli.command {
        Commands::Init => cmd_init(),
        Commands::Up { no_pac } => cmd_up(no_pac).await,
        Commands::Down => cmd_down(),
        Commands::Status => cmd_status().await,
        Commands::Mcp => {
            let path = flag_config_path()?;
            tokio::task::spawn_blocking(move || mcp::serve(path)).await?
        }
        Commands::Phone => cmd_phone(),
        Commands::Ts { profile, args } => passthrough(&profile, None, args),
        Commands::File { profile, args } => passthrough(&profile, Some("file"), args),
        Commands::Cert { profile, args } => passthrough(&profile, Some("cert"), args),
        Commands::Lock { profile, args } => passthrough(&profile, Some("lock"), args),
        Commands::Ping { profile, args } => passthrough(&profile, Some("ping"), args),
        Commands::Whois { profile, args } => passthrough(&profile, Some("whois"), args),
        Commands::Test { hostname } => cmd_test(&hostname),
        Commands::Env => cmd_env(),
        Commands::Run { command } => cmd_run(command).await,
        Commands::Ssh { target, args } => cmd_ssh(&target, args),
        Commands::ServePac => cmd_serve_pac().await,
        Commands::DialProfile {
            profile,
            host,
            port,
        } => cmd_dial_profile(&profile, &host, port).await,
        Commands::Profile { action } => cmd_profile(action).await,
        Commands::Tunnel { action } => cmd_tunnel(action),
        Commands::License { action } => cmd_license(action),
    }
}

fn cmd_init() -> Result<()> {
    let (_, path) = load()?;
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let mut cfg = Config::default();
    cfg.profiles.insert(
        "personal".into(),
        Profile {
            suffixes: vec![".home-lab.ts.net".into()],
            ..Default::default()
        },
    );
    cfg.profiles.insert(
        "work".into(),
        Profile {
            suffixes: vec![".work.ts.net".into()],
            ..Default::default()
        },
    );
    cfg.save(&path)?;
    println!(
        "wrote {} — edit suffixes to match your tailnets, then `tailfuse up`",
        path.display()
    );
    Ok(())
}

fn cmd_phone() -> Result<()> {
    let (cfg, _) = load()?;
    let out = sync::link(&cfg, &sync::computer_name())?;
    println!("Scan this with Tailfuse on your phone (Sync from your computer), or open the link on it. It carries no passwords or keys.");
    println!();
    println!("{}", sync::qr_terminal(&out.link)?);
    println!();
    println!("{}", out.link);
    if out.tunnels_dropped {
        println!();
        println!("Local ports were left out: the setup was too big for one code.");
    }
    Ok(())
}

async fn cmd_up(no_pac: bool) -> Result<()> {
    let (cfg, _) = load()?;
    license::check(cfg.profiles.len(), &cfg.license)?;
    cfg.validate()?;

    let set = daemon::DaemonSet::start(&cfg).await?;

    // Per-profile SOCKS5 ports, in config order.
    let mut socks_ports = BTreeMap::new();
    for (i, name) in cfg.profiles.keys().enumerate() {
        let port = config::profile_socks_port(i);
        socks_ports.insert(name.clone(), port);
    }
    let routes = Arc::new(router::RouteTable::build(&cfg, &socks_ports));
    let router = Arc::new(router::Router::new(
        &cfg,
        &cfg.router.listen,
        (*routes).clone(),
    ));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let router_addr = router
        .clone()
        .serve(&cfg.router.listen, shutdown_rx.clone())
        .await?;
    // Populate the PAC before making it available to browsers.
    set.learn_initial(&cfg, &router.routes()).await;
    daemon::spawn_learning(set.clone(), router.routes(), shutdown_rx);
    println!("router listening on {router_addr} (PAC: http://{router_addr}/tailfuse.pac)");

    // Tunnels.
    let (tun_tx, tun_rx) = watch::channel(false);
    let mut tunnel_handles = Vec::new();
    for t in &cfg.tunnels {
        match tunnels::spawn(t, routes.clone(), tun_rx.clone()).await {
            Ok(h) => {
                println!(
                    "tunnel {:?}: {} → {} via {:?}",
                    h.name, h.listen, h.target, h.profile
                );
                tunnel_handles.push(h);
            }
            Err(e) => eprintln!("tunnel {:?}: {e:#}", t.name),
        }
    }

    let pac_url = format!("http://{}/tailfuse.pac", cfg.router.listen);
    let mut pac_set = false;
    if !no_pac {
        match sysproxy::apply(&pac_url) {
            Ok(()) => {
                pac_set = true;
                println!("system PAC configured — Ctrl-C removes it");
            }
            Err(e) => eprintln!("warning: {e:#}"),
        }
    }

    println!("tailfuse is up. Ctrl-C to stop.");
    wait_for_ctrl_c().await;
    println!("\nshutting down…");
    let _ = shutdown_tx.send(true);
    let _ = tun_tx.send(true);
    if pac_set {
        if let Err(e) = sysproxy::clear() {
            eprintln!("warning: clearing PAC: {e:#}");
        }
    }
    for h in tunnel_handles {
        h.task.abort();
    }
    set.stop().await;
    Ok(())
}

async fn wait_for_ctrl_c() {
    let _ = tokio::signal::ctrl_c().await;
}

fn cmd_down() -> Result<()> {
    sysproxy::clear()?;
    println!("system PAC cleared (embedded nodes exit with `tailfuse up`; none run as a daemon)");
    Ok(())
}

async fn cmd_status() -> Result<()> {
    let (cfg, path) = load()?;
    if let Some(line) = all_apps_line(&path) {
        println!("{line}\n");
    }
    // "Every app": the tunnel holds the tailnets, and the app records their state. Starting this
    // computer's own nodes to ask would put them online beside the tunnel's.
    if tailfuse_core::allapps::chosen(&path) {
        // An app before 0.1.42 records no profiles: ask the nodes as before.
        let recorded =
            tailfuse_core::allapps::read(&path).filter(|s| s.fresh() && !s.profiles.is_empty());
        if let Some(st) = recorded {
            print_profiles(st.profiles.iter().map(|p| {
                (
                    p.name.clone(),
                    p.state(),
                    p.hostname.clone(),
                    p.ips.join(", "),
                )
            }));
            return Ok(());
        }
    }
    let set = daemon::DaemonSet::start(&cfg).await?;
    let rows: Vec<_> = set
        .status()
        .await
        .into_iter()
        .map(|ps| {
            let state = if !ps.error.is_empty() {
                format!("error: {}", ps.error)
            } else if ps.online {
                "online".to_string()
            } else {
                "logged out".to_string()
            };
            (ps.name, state, ps.hostname, ps.tailscale_ips.join(", "))
        })
        .collect();
    print_profiles(rows);
    set.stop().await;
    Ok(())
}

/// The profile table of `tailfuse status`: (profile, state, hostname, Tailscale IPs).
fn print_profiles(rows: impl IntoIterator<Item = (String, String, String, String)>) {
    let rows: Vec<_> = rows.into_iter().collect();
    // Columns as wide as their longest entry (a tailnet named "ideasforchange" pushed the rest out).
    let w = |f: fn(&(String, String, String, String)) -> usize, min: usize| {
        rows.iter().map(f).max().unwrap_or(0).max(min)
    };
    let (wn, ws, wh) = (
        w(|r| r.0.chars().count(), 7),
        w(|r| r.1.chars().count(), 5),
        w(|r| r.2.chars().count(), 8),
    );
    println!(
        "{:<wn$}  {:<ws$}  {:<wh$}  TAILSCALE IPs",
        "PROFILE", "STATE", "HOSTNAME"
    );
    for (name, state, hostname, ips) in &rows {
        println!("{name:<wn$}  {state:<ws$}  {hostname:<wh$}  {ips}");
    }
}

/// What the Mac app last heard from the "Every app" tunnel (tailfuse_core::allapps), when the
/// mode is chosen.
fn all_apps_line(cfg_path: &std::path::Path) -> Option<String> {
    use tailfuse_core::allapps;
    if !allapps::chosen(cfg_path) {
        return None;
    }
    Some(match allapps::read(cfg_path) {
        Some(st) if st.fresh() => match st.synthetic_only_note() {
            Some(note) => format!("Every app: on, synthetic-only. {note}"),
            None if st.active => "Every app: on; the tunnel holds the Tailscale ranges.".into(),
            None => "Every app: on; the tunnel is not connected.".into(),
        },
        _ => "Every app: on (the tunnel's state is unknown: open the Tailfuse app to refresh it)."
            .into(),
    })
}

fn cmd_test(hostname: &str) -> Result<()> {
    let (cfg, _) = load()?;
    match cfg.owner(hostname) {
        Some((name, _)) => println!("{hostname} → profile {name:?}"),
        None => println!("{hostname} → not owned by any profile (would be refused)"),
    }
    Ok(())
}

fn cmd_env() -> Result<()> {
    let (cfg, _) = load()?;
    let addr = &cfg.router.listen;
    println!("export all_proxy=socks5h://{addr}");
    println!("export ALL_PROXY=socks5h://{addr}");
    println!("# only owned hostnames resolve through the proxy; everything else bypasses");
    println!("export no_proxy=localhost,127.0.0.1");
    println!("export NO_PROXY=localhost,127.0.0.1");
    Ok(())
}

async fn cmd_run(command: Vec<String>) -> Result<()> {
    let (cmd, args) = command
        .split_first()
        .context("usage: tailfuse run <command> [args...]")?;
    let (cfg, _) = load()?;
    cfg.validate()?;

    let set = daemon::DaemonSet::start(&cfg).await?;
    let mut socks_ports = BTreeMap::new();
    for (i, name) in cfg.profiles.keys().enumerate() {
        socks_ports.insert(name.clone(), config::profile_socks_port(i));
    }
    let routes = router::RouteTable::build(&cfg, &socks_ports);
    let router = Arc::new(router::Router::new(&cfg, &cfg.router.listen, routes));
    let (_tx, rx) = watch::channel(false);
    router.clone().serve(&cfg.router.listen, rx.clone()).await?;
    // The child may make requests as soon as it starts.
    set.learn_initial(&cfg, &router.routes()).await;
    daemon::spawn_learning(set.clone(), router.routes(), rx);
    let addr = cfg.router.listen.clone();

    let mut child = tokio::process::Command::new(cmd)
        .args(args)
        .env("all_proxy", format!("socks5h://{addr}"))
        .env("ALL_PROXY", format!("socks5h://{addr}"))
        .env("http_proxy", format!("socks5h://{addr}"))
        .env("HTTP_PROXY", format!("socks5h://{addr}"))
        .env("https_proxy", format!("socks5h://{addr}"))
        .env("HTTPS_PROXY", format!("socks5h://{addr}"))
        .env("no_proxy", "localhost,127.0.0.1")
        .env("NO_PROXY", "localhost,127.0.0.1")
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()?;
    let status = child.wait().await?;
    set.stop().await;
    std::process::exit(status.code().unwrap_or(1));
}

fn cmd_ssh(target: &str, args: Vec<String>) -> Result<()> {
    let (cfg, path) = load()?;
    let host = target
        .rsplit('@')
        .next()
        .unwrap_or(target)
        .split(':')
        .next()
        .unwrap_or(target);
    let name = match cfg.owner(host) {
        Some((name, _)) => name.to_string(),
        None => {
            // The computer may already reach it (the Tailscale app, or Tailfuse's "Every app"
            // tunnel holding the ranges): then plain ssh is the route, and no daemon is started.
            if reachable_directly(host, ssh_port(&args)) {
                return exec_ssh(std::process::Command::new("ssh").arg(target).args(&args));
            }
            let is_tailnet_ip = host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| router::is_tailscale_ip(&ip));
            match cfg.profiles.keys().collect::<Vec<_>>().as_slice() {
                [only] if is_tailnet_ip => only.to_string(),
                _ if is_tailnet_ip => bail!(
                    "{host} is a Tailscale address, and tailnets share that range: use the device's \
                     MagicDNS name (e.g. name.<tailnet>.ts.net), which says which profile owns it"
                ),
                _ => bail!("no profile owns hostname {host:?}, and it is not reachable directly"),
            }
        }
    };
    let name = name.as_str();
    let self_exe = std::env::current_exe()?;
    let proxy = format!(
        "ProxyCommand={} --config {} dial-profile {} %h %p",
        shell_quote(&self_exe.display().to_string()),
        shell_quote(&path.display().to_string()),
        shell_quote(name)
    );
    exec_ssh(
        std::process::Command::new("ssh")
            .arg("-o")
            .arg(proxy)
            .arg(target)
            .args(args),
    )
}

fn exec_ssh(cmd: &mut std::process::Command) -> Result<()> {
    cmd.stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());
    let status = cmd.status()?;
    std::process::exit(status.code().unwrap_or(1));
}

/// The port an ssh invocation names with `-p`, else 22.
fn ssh_port(args: &[String]) -> u16 {
    args.windows(2)
        .find(|w| w[0] == "-p")
        .and_then(|w| w[1].parse().ok())
        .or_else(|| {
            args.iter()
                .find_map(|a| a.strip_prefix("-p").and_then(|p| p.parse().ok()))
        })
        .unwrap_or(22)
}

/// Whether this computer already opens a TCP connection to host:port on its own, within 3 s.
fn reachable_directly(host: &str, port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let host = host.trim_matches(['[', ']']);
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|a| TcpStream::connect_timeout(&a, std::time::Duration::from_secs(3)).is_ok())
}

async fn cmd_serve_pac() -> Result<()> {
    let (cfg, _) = load()?;
    let routes = router::RouteTable::build(&cfg, &BTreeMap::new());
    let router = Arc::new(router::Router::new(&cfg, &cfg.router.listen, routes));
    let (_tx, rx) = watch::channel(false);
    let addr = router.clone().serve(&cfg.router.listen, rx).await?;
    println!("PAC URL: http://{addr}/tailfuse.pac");
    println!("Press Ctrl-C to stop.");
    wait_for_ctrl_c().await;
    Ok(())
}

async fn cmd_dial_profile(profile: &str, host: &str, port: u16) -> Result<()> {
    // Standalone dial used as ssh ProxyCommand: start just this profile's
    // daemon, wait for it to connect, then `tailscale nc` pipes stdio over
    // the tailnet.
    let (cfg, _) = load()?;
    let prof = cfg
        .profiles
        .get(profile)
        .with_context(|| format!("no such profile {profile:?}"))?
        .clone();
    let socket = config::profile_socket(profile);
    // The app (or `tailfuse up`) may already run this profile: use its node rather than start a
    // second one on the same state.
    let set = if daemon::tailscale_cli(&socket, &["status"]).await.is_ok() {
        None
    } else {
        let mut single = cfg.clone();
        single.profiles = BTreeMap::from([(profile.to_string(), prof)]);
        Some(daemon::DaemonSet::start(&single).await?)
    };

    let mut ready = false;
    for _ in 0..120 {
        if daemon::tailscale_cli(&socket, &["status"]).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if !ready {
        if let Some(set) = &set {
            set.stop().await;
        }
        bail!("profile {profile:?} did not become ready");
    }
    let bin = daemon::find_tailscale().context("tailscale CLI not found")?;
    let status = std::process::Command::new(bin)
        .arg("--socket")
        .arg(&socket)
        .arg("nc")
        .arg(format!("{host}:{port}"))
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::null())
        .status()?;
    if let Some(set) = &set {
        set.stop().await;
    }
    std::process::exit(status.code().unwrap_or(1));
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

async fn cmd_profile(action: ProfileAction) -> Result<()> {
    let (mut cfg, path) = load()?;
    match action {
        ProfileAction::List => {
            for (n, p) in &cfg.profiles {
                let mut line = format!("{n}: {}", p.suffixes.join(", "));
                if p.accept_routes {
                    line.push_str(" (accept-routes)");
                }
                if !p.exit_node.is_empty() {
                    line.push_str(&format!(" (exit-node: {})", p.exit_node));
                }
                println!("{line}");
            }
            println!();
            println!("{}", license::status(cfg.profiles.len(), &cfg.license));
        }
        ProfileAction::Add {
            name,
            suffixes,
            accept_routes,
            exit_node,
            auth_key,
            ephemeral,
            hostname,
            advertise_routes,
            advertise_exit_node,
            exit_node_allow_lan_access,
            ssh,
            shields_up,
            advertise_tags,
            serve,
        } => {
            if cfg.profiles.contains_key(&name) {
                bail!("profile {name:?} already exists");
            }
            let mut entries = Vec::new();
            for spec in &serve {
                let (funnel, rest) = match spec.strip_prefix("funnel:") {
                    Some(r) => (true, r),
                    None => (false, spec.as_str()),
                };
                let (port, target) = rest
                    .split_once('=')
                    .with_context(|| format!("--serve {spec:?}: expected [funnel:]PORT=TARGET"))?;
                entries.push(tailfuse_core::config::ServeEntry {
                    port: port
                        .parse()
                        .with_context(|| format!("--serve {spec:?}: bad port"))?,
                    target: target.to_string(),
                    funnel,
                });
            }
            cfg.profiles.insert(
                name.clone(),
                Profile {
                    suffixes,
                    accept_routes,
                    exit_node: exit_node.unwrap_or_default(),
                    auth_key: auth_key.unwrap_or_default(),
                    ephemeral,
                    hostname: hostname.unwrap_or_default(),
                    advertise_routes,
                    advertise_exit_node,
                    exit_node_allow_lan_access,
                    ssh,
                    shields_up,
                    advertise_tags,
                    serve: entries,
                    ..Default::default()
                },
            );
            cfg.validate()?;
            license::check(cfg.profiles.len(), &cfg.license)?;
            cfg.save(&path)?;
            println!("added profile {name:?} — run `tailfuse profile login {name}`");
        }
        ProfileAction::Remove { name } => {
            if cfg.profiles.remove(&name).is_none() {
                bail!("no such profile {name:?}");
            }
            cfg.save(&path)?;
            println!(
                "removed profile {name:?} (state kept at {})",
                config::profile_state_dir(&name).display()
            );
        }
        ProfileAction::Login { name } => match daemon::login(&cfg, &name).await? {
            Some(url) => {
                open_browser(&url);
                println!(
                    "open this URL to authenticate profile {name:?}:\n\n  {url}\n\nauthenticated."
                )
            }
            None => println!("profile {name:?} authenticated via auth key"),
        },
        ProfileAction::Import { name } => cmd_profile_import(&mut cfg, &path, &name).await?,
    }
    Ok(())
}

/// Open a URL in the user's browser (best effort, every platform).
fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).status();
    #[cfg(target_os = "windows")]
    let _ = std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", url])
        .status();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).status();
}

/// `tailfuse profile import <name>`: read the tailnet the official Tailscale
/// app is logged into, create a profile owning its MagicDNS suffix, then
/// authenticate a fresh node in that tailnet through the browser OAuth flow
/// (the daemon catches the localhost callback itself; this returns once the
/// control plane answers).
async fn cmd_profile_import(cfg: &mut Config, path: &std::path::Path, name: &str) -> Result<()> {
    if cfg.profiles.contains_key(name) {
        bail!("profile {name:?} already exists");
    }
    let suffix = daemon::detect_official_tailnet_suffix()
        .await
        .context("could not read the official Tailscale client's tailnet — is Tailscale installed, running and logged in?")?;
    let suffix = format!(".{suffix}");
    cfg.profiles.insert(
        name.to_string(),
        Profile {
            suffixes: vec![suffix.clone()],
            ..Default::default()
        },
    );
    cfg.validate()?;
    license::check(cfg.profiles.len(), &cfg.license)?;
    cfg.save(path)?;
    println!(
        "created profile {name:?} owning {suffix} — authenticating a new node in that tailnet"
    );

    // Spin up just this profile's daemon and run the browser login; the
    // official client's tailnet is unaffected (userspace node, own state).
    let mut single = cfg.clone();
    single.profiles = BTreeMap::from([(name.to_string(), cfg.profiles[name].clone())]);
    let set = daemon::DaemonSet::start(&single).await?;
    let url = daemon::login_start(cfg, name).await;
    match url {
        Ok(Some(url)) => {
            open_browser(&url);
            println!("finish sign-in in the browser: {url}");
            daemon::login_wait(name).await?;
        }
        Ok(None) => (),
        Err(e) => {
            set.stop().await;
            return Err(e);
        }
    }
    set.stop().await;
    println!("profile {name:?} imported and authenticated — `tailfuse up` connects it");
    Ok(())
}

fn cmd_tunnel(action: TunnelAction) -> Result<()> {
    let (mut cfg, path) = load()?;
    match action {
        TunnelAction::List => {
            for t in &cfg.tunnels {
                println!(
                    "{}: {} → {} (profile {:?})",
                    t.name, t.listen, t.target, t.profile
                );
            }
        }
        TunnelAction::Add {
            name,
            listen,
            target,
            profile,
        } => {
            cfg.tunnels.push(Tunnel {
                name: name.clone(),
                profile,
                listen,
                target,
            });
            cfg.validate()?;
            cfg.save(&path)?;
            println!("tunnel {name:?} added — active after `tailfuse up`");
        }
        TunnelAction::Remove { name } => {
            let before = cfg.tunnels.len();
            cfg.tunnels.retain(|t| t.name != name);
            if cfg.tunnels.len() == before {
                bail!("no tunnel {name:?}");
            }
            cfg.save(&path)?;
        }
    }
    Ok(())
}

fn cmd_license(action: LicenseAction) -> Result<()> {
    let (mut cfg, path) = load()?;
    match action {
        LicenseAction::Activate { key } => {
            // A short code is exchanged for a signed key at tailfuse.com first.
            let key = if license::is_code(&key) {
                license::redeem(&key)?
            } else {
                key
            };
            let lic = license::verify(&key).context("activation failed")?;
            license::check(cfg.profiles.len(), &key)?;
            cfg.license = key;
            cfg.save(&path)?;
            println!("activated for {} (updates included forever)", lic.email);
        }
        LicenseAction::Status => println!("{}", license::status(cfg.profiles.len(), &cfg.license)),
    }
    Ok(())
}

#[cfg(test)]
mod ssh_tests {
    use super::ssh_port;

    #[test]
    fn ssh_port_reads_dash_p_either_form() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(ssh_port(&a(&[])), 22);
        assert_eq!(ssh_port(&a(&["-p", "2222", "uptime"])), 2222);
        assert_eq!(ssh_port(&a(&["-p2200"])), 2200);
        assert_eq!(ssh_port(&a(&["-i", "key", "hostname"])), 22);
    }
}
