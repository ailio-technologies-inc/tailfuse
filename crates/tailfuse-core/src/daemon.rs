//! Profile daemon management: one `tailscaled` subprocess per tailnet, run in
//! userspace networking mode so nothing touches the system routing table,
//! DNS, or firewall. Each instance exposes a dedicated local SOCKS5 proxy
//! which the router fans out to by hostname suffix.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

/// Search PATH for a binary, splitting on the platform separator.
fn which_in_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|cand| cand.exists())
    })
}

use crate::config;

#[derive(Debug, Clone, Default)]
pub struct ProfileStatus {
    pub name: String,
    pub running: bool,
    pub online: bool,
    pub hostname: String,
    pub tailscale_ips: Vec<String>,
    pub error: String,
    /// The login this node is signed in with, when known.
    pub account: String,
    /// Signed in but switched off (`tailscale down`): a deliberate disconnect.
    pub paused: bool,
    /// On its way up: the daemon is starting or reaching its tailnet (not yet
    /// answering, or `Starting`/`NoState`). A node waiting for a sign-in is not.
    pub connecting: bool,
}

/// What Tailscale reports when a tailnet's policy needs its logging left on.
const LOGGING_REQUIRED: &str = "requires logging";

/// The login name of the signed-in user in a `tailscale status --json` text.
fn account_from_status(text: &str) -> String {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return String::new();
    };
    let id = v["Self"]["UserID"].to_string();
    v["User"][id.as_str()]["LoginName"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[derive(Debug, Deserialize)]
struct StatusJson {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "Self")]
    self_: Option<SelfJson>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
    #[serde(rename = "Health")]
    health: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct SelfJson {
    #[serde(rename = "HostName")]
    hostname: Option<String>,
}

/// A sidecar shipped beside Tailfuse (Tauri's `externalBin` layout), or a
/// runtime packaged beside the CLI. It must be a file, not a same-named symlink
/// to an installed client.
fn binary_next_to(exe: &Path, name: &str) -> Option<PathBuf> {
    let path = exe
        .parent()?
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::symlink_metadata(&path)
        .ok()?
        .file_type()
        .is_file()
        .then_some(path)
}

fn bundled_binary(name: &str) -> Option<PathBuf> {
    binary_next_to(&std::env::current_exe().ok()?, name).or_else(|| installed_app_binary(name))
}

/// The runtime inside an installed Tailfuse.app, for a CLI that lives elsewhere (~/.local/bin,
/// cargo install): it is the same runtime the app runs, so the CLI needs no Tailscale install.
fn installed_app_binary(name: &str) -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let mut apps = vec![PathBuf::from("/Applications")];
    if let Some(home) = dirs::home_dir() {
        apps.push(home.join("Applications"));
    }
    apps.into_iter()
        .find_map(|dir| binary_next_to(&dir.join("Tailfuse.app/Contents/MacOS/tailfuse-app"), name))
}

/// Find tailscaled for Tailfuse's own profiles: explicit override, the bundled
/// runtime, then a system installation for source-built CLI installs.
pub fn find_tailscaled() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TAILSCALED_PATH") {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = bundled_binary("tailscaled") {
        return Some(p);
    }
    for cand in [
        "/opt/homebrew/bin/tailscaled",
        "/usr/local/bin/tailscaled",
        "/usr/bin/tailscaled",
        "/usr/sbin/tailscaled",
        "/Applications/Tailscale.app/Contents/MacOS/tailscaled", // standalone macOS variant
    ] {
        let p = Path::new(cand);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    // PATH last: a program earlier on PATH must not stand in for an installed one.
    which_in_path("tailscaled")
}

/// Find the CLI used to control Tailfuse's own profile daemons.
pub fn find_tailscale() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("TAILSCALE_PATH") {
        return Some(PathBuf::from(p));
    }
    if let Some(p) = bundled_binary("tailscale") {
        return Some(p);
    }
    find_system_tailscale()
}

/// Find the installed client's CLI only for the optional official-app
/// integration. This must not resolve to Tailfuse's own bundled sidecar.
fn find_system_tailscale() -> Option<PathBuf> {
    for cand in [
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/usr/bin/tailscale",
        "/usr/sbin/tailscale",
    ] {
        let p = Path::new(cand);
        if p.exists() {
            return Some(p.to_path_buf());
        }
    }
    which_in_path("tailscale")
}

struct RunningProfile {
    child: Child,
    /// Stops `child` if Tailfuse dies without cleaning up (see `watchdog`);
    /// dropped, and so ended, with the profile on a normal stop.
    _watchdog: Option<Child>,
    socks_port: u16,
    socket: PathBuf,
}

/// Owns the per-profile tailscaled processes of a running session. Clones
/// share the same processes.
#[derive(Clone)]
pub struct DaemonSet {
    inner: Arc<Mutex<BTreeMap<String, RunningProfile>>>,
}

impl Default for DaemonSet {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
}

impl DaemonSet {
    /// Start one tailscaled per profile. Already-authenticated profiles come
    /// up on their own; others sit logged-out until `login`.
    pub async fn start(cfg: &config::Config) -> Result<Self> {
        cfg.validate()?;
        let tailscaled = find_tailscaled().context(
            "tailscaled not found — reinstall Tailfuse to restore its bundled runtime, or set TAILSCALED_PATH",
        )?;
        let set = Self::default();
        for (index, (name, prof)) in cfg.profiles.iter().enumerate() {
            let socks_port = config::profile_socks_port(index);
            let state_dir = config::profile_state_dir(name);
            let socket = config::profile_socket(name);
            config::ensure_private_dir(&state_dir)?;
            // A tailscaled left over from a Tailfuse that was killed (not
            // quit) still holds this tailnet's state; a second one would then
            // fail, and the first listens on a socket file that is about to be
            // replaced, so nothing could reach either. Stop it first; one a
            // live Tailfuse still runs refuses the start instead.
            stop_orphans(&socket)
                .await
                .with_context(|| format!("profile {name:?}"))?;
            if socket.exists() {
                let _ = std::fs::remove_file(&socket);
            }

            let log_path = config::state_dir().join(format!("{name}.log"));
            let log_file = config::private_log(&log_path)?;
            let err_file = log_file.try_clone()?;

            let mut cmd = Command::new(&tailscaled);
            cmd.args([
                "--tun=userspace-networking".as_ref(),
                OsStr::new("--statedir"),
                state_dir.as_os_str(),
                OsStr::new("--socket"),
                socket.as_os_str(),
                OsStr::new("--socks5-server"),
                OsStr::new(&format!("127.0.0.1:{socks_port}")),
            ]);
            // Tailscale's own log upload stays off unless the tailnet demands it.
            if !prof.tailscale_logs {
                cmd.arg("--no-logs-no-support");
            }
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::from(log_file))
                .stderr(Stdio::from(err_file))
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("starting tailscaled for profile {name:?}"))?;

            kill_with_tailfuse(&child);
            let _watchdog = child.id().and_then(watchdog);
            set.inner.lock().await.insert(
                name.clone(),
                RunningProfile {
                    child,
                    _watchdog,
                    socks_port,
                    socket: socket.clone(),
                },
            );

            // Apply prefs now if the profile is already authenticated.
            let _ = apply_profile_prefs(name, prof, &socket).await;
            // A tailnet the switch has turned off stays off: a signed-in node
            // would otherwise reconnect on every spawn, dragging every
            // tailnet up whenever one of them connects. Wait until the daemon
            // answers, then hold it down in the background.
            if !prof.connected {
                let socket = socket.clone();
                let name = name.clone();
                tokio::spawn(async move {
                    for _ in 0..20 {
                        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                        if tailscale_cli(&socket, &["status", "--json"]).await.is_ok() {
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(10),
                                tailscale_cli(&socket, &["down"]),
                            )
                            .await;
                            tracing::info!(profile = name, "held disconnected (switch off)");
                            break;
                        }
                    }
                });
            }
            tracing::info!(profile = name, %socks_port, "tailscaled started (userspace mode)");
        }
        Ok(set)
    }

    pub async fn socks_port(&self, profile: &str) -> Option<u16> {
        self.inner.lock().await.get(profile).map(|r| r.socks_port)
    }

    pub async fn socket(&self, profile: &str) -> Option<PathBuf> {
        self.inner
            .lock()
            .await
            .get(profile)
            .map(|r| r.socket.clone())
    }

    /// What each running tailnet serves, for routing beyond configured suffixes:
    /// the Tailscale addresses of its online devices (not this node's own) and
    /// the domains its Tailscale DNS answers (split-DNS routes and search
    /// domains). A tailnet that doesn't answer is left out of this round.
    pub async fn learn(&self) -> Vec<(String, Vec<std::net::IpAddr>, Vec<String>)> {
        let sockets: Vec<(String, PathBuf)> = self
            .inner
            .lock()
            .await
            .iter()
            .map(|(n, r)| (n.clone(), r.socket.clone()))
            .collect();
        let mut out = Vec::new();
        for (name, socket) in sockets {
            let Ok(text) = tailscale_cli(&socket, &["status", "--json"]).await else {
                continue;
            };
            let ips = online_peer_ips(&text);
            let domains = tailscale_cli(&socket, &["dns", "status"])
                .await
                .map(|t| served_domains(&t))
                .unwrap_or_default();
            out.push((name, ips, domains));
        }
        out
    }

    /// Populate the routing table before startup finishes. Retry briefly while
    /// the daemons come up, rather than letting the first tailnet with data end
    /// the wait for every other connected tailnet.
    pub async fn learn_initial(&self, cfg: &config::Config, routes: &crate::router::RouteTable) {
        for _ in 0..8 {
            let learned = self.learn().await;
            let complete = initial_learning_complete(cfg, &learned);
            for (name, ips, domains) in &learned {
                routes.set_learned(name, ips, domains);
            }
            if complete {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }

    /// Poll `tailscale status --json` per profile.
    pub async fn status(&self) -> Vec<ProfileStatus> {
        let map = self.inner.lock().await;
        let mut out = Vec::new();
        for (name, r) in map.iter() {
            let mut ps = ProfileStatus {
                name: name.clone(),
                running: true,
                ..Default::default()
            };
            match tailscale_cli(&r.socket, &["status", "--json"]).await {
                Ok(text) => match serde_json::from_str::<StatusJson>(&text) {
                    Ok(st) => {
                        ps.account = account_from_status(&text);
                        if st
                            .health
                            .iter()
                            .flatten()
                            .any(|h| h.contains(LOGGING_REQUIRED))
                        {
                            ps.error = "This tailnet requires Tailscale's logging. Remove it here and add it again with Sign in with Tailscale.".into();
                        }
                        ps.paused = st.backend_state.as_deref() == Some("Stopped");
                        ps.online = st.backend_state.as_deref() == Some("Running");
                        ps.connecting =
                            matches!(st.backend_state.as_deref(), Some("Starting" | "NoState"));
                        if let Some(s) = st.self_ {
                            ps.hostname = s.hostname.unwrap_or_default();
                        }
                        ps.tailscale_ips = st.tailscale_ips.unwrap_or_default();
                    }
                    Err(e) => ps.error = format!("parsing status: {e}"),
                },
                Err(e) => {
                    // A daemon that does not answer yet is still starting.
                    ps.connecting = true;
                    ps.error = e.to_string();
                }
            }
            out.push(ps);
        }
        out
    }

    pub async fn stop(&self) {
        let mut map = self.inner.lock().await;
        for (name, r) in map.iter_mut() {
            let _ = r.child.start_kill();
            tracing::info!(profile = name, "tailscaled stopped");
        }
        map.clear();
    }
}

/// A small `sh` that outlives Tailfuse if Tailfuse is killed: it polls once a
/// second, and when Tailfuse's process is gone it stops `child` (a SIGKILL'd
/// parent cannot clean up, and macOS has no parent-death signal). It checks the
/// pid still runs tailscaled before stopping it, and exits on its own once the
/// daemon is gone. On a normal stop Tailfuse ends it (kill_on_drop). Unix only;
/// on Windows, `kill_with_tailfuse` does this job.
fn watchdog(child: u32) -> Option<Child> {
    #[cfg(unix)]
    {
        const SCRIPT: &str = r#"p=$1; c=$2
while kill -0 "$p" 2>/dev/null && kill -0 "$c" 2>/dev/null; do sleep 1; done
if ! kill -0 "$p" 2>/dev/null; then
  ps -p "$c" -o command= 2>/dev/null | grep -q tailscaled && kill "$c" 2>/dev/null
fi"#;
        Command::new("/bin/sh")
            .args(["-c", SCRIPT, "tailfuse-watchdog"])
            .arg(std::process::id().to_string())
            .arg(child.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()
    }
    #[cfg(not(unix))]
    {
        let _ = child;
        None
    }
}

/// Windows: put `child` in a job object that ends every process in it when
/// Tailfuse's last handle to the job closes, which the OS does when Tailfuse
/// exits for any reason, a kill included. Elsewhere this does nothing (Unix
/// uses `watchdog`).
fn kill_with_tailfuse(child: &Child) {
    #[cfg(windows)]
    {
        use std::sync::OnceLock;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        // One job for the whole session, created on first use and never
        // closed by us: the OS closes it, and so ends the daemons, when
        // Tailfuse exits.
        static JOB: OnceLock<usize> = OnceLock::new();
        let job = *JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            job as usize
        });
        if job == 0 {
            return;
        }
        if let Some(handle) = child.raw_handle() {
            unsafe {
                AssignProcessToJobObject(job as _, handle as _);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = child;
}

/// True when every connected tailnet returned routing data. An empty report
/// can mean its daemon is still starting, so keep retrying until the caller's
/// time limit; tailnets with genuinely nothing extra to learn only incur that
/// bounded startup wait.
fn initial_learning_complete(
    cfg: &config::Config,
    learned: &[(String, Vec<std::net::IpAddr>, Vec<String>)],
) -> bool {
    cfg.profiles
        .iter()
        .filter(|(_, profile)| profile.connected)
        .all(|(name, _)| {
            learned.iter().any(|(learned_name, ips, domains)| {
                learned_name == name && (!ips.is_empty() || !domains.is_empty())
            })
        })
}

/// Keep `routes` up to date with what each tailnet serves: now, then every 30
/// seconds, until `shutdown` turns true.
pub fn spawn_learning(
    daemons: DaemonSet,
    routes: std::sync::Arc<crate::router::RouteTable>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut wait = std::time::Duration::ZERO;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return; }
                }
            }
            for (name, ips, domains) in daemons.learn().await {
                routes.set_learned(&name, &ips, &domains);
            }
            routes.recheck_hosts().await;
            wait = std::time::Duration::from_secs(30);
        }
    });
}

/// Tailscale addresses of the online peers in a `tailscale status --json`.
fn online_peer_ips(text: &str) -> Vec<std::net::IpAddr> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let Some(peers) = v["Peer"].as_object() else {
        return Vec::new();
    };
    peers
        .values()
        .filter(|p| p["Online"].as_bool().unwrap_or(false))
        .flat_map(|p| p["TailscaleIPs"].as_array().cloned().unwrap_or_default())
        .filter_map(|ip| ip.as_str()?.parse().ok())
        .collect()
}

/// The domains a tailnet's DNS answers, from `tailscale dns status`: its
/// split-DNS routes and search domains. Tailscale's own `ts.net` route (the
/// same on every tailnet) and single-label names are left out, so no tailnet
/// claims another's MagicDNS names or a whole top-level domain.
fn served_domains(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut section = "";
    for line in text.lines() {
        let t = line.trim();
        if t.ends_with(':') && !t.starts_with('-') {
            section = if t.starts_with("Split DNS Routes") {
                "split"
            } else if t == "Search Domains:" {
                "search"
            } else {
                ""
            };
            continue;
        }
        if t.starts_with("===") {
            section = "";
            continue;
        }
        let Some(item) = t.strip_prefix("- ") else {
            continue;
        };
        if section.is_empty() {
            continue;
        }
        let domain = item
            .split("->")
            .next()
            .unwrap_or("")
            .trim()
            .trim_end_matches('.')
            .to_lowercase();
        if domain.is_empty() || !domain.contains('.') || domain == "ts.net" {
            continue;
        }
        if !out.contains(&domain) {
            out.push(domain);
        }
    }
    out
}

/// The `(pid, ppid)` of every `tailscaled` in a `ps -axo pid=,ppid=,command=`
/// listing that serves `socket`.
#[cfg_attr(not(unix), allow(dead_code))]
fn socket_holders(ps: &str, socket: &Path) -> Vec<(i32, i32)> {
    let needle = format!("--socket {}", socket.display());
    ps.lines()
        .filter(|l| l.contains("tailscaled") && orphan_matches(l, &needle))
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        })
        .collect()
}

/// Stop any orphaned `tailscaled` still serving `socket`: one whose Tailfuse is
/// gone, so the system has re-parented it to launchd/init (parent pid 1).
///
/// A daemon whose parent is alive belongs to another running Tailfuse (the
/// app, or a `tailfuse up` in a terminal). It is never touched, and the
/// profile is refused: the caller would otherwise delete that daemon's socket
/// file and start a second daemon on it, and the second one, failing on the
/// SOCKS port the first holds, leaves a dead socket file behind. The running
/// Tailfuse's node then answers nothing ("connection refused" on
/// `ailio.sock`) until it is restarted. Unix only: on Windows the job object
/// ends a Tailfuse's daemons with it.
async fn stop_orphans(socket: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let Ok(out) = Command::new("ps")
            .args(["-axo", "pid=,ppid=,command="])
            .output()
            .await
        else {
            return Ok(());
        };
        let holders = socket_holders(&String::from_utf8_lossy(&out.stdout), socket);
        let me = std::process::id() as i32;
        if let Some((pid, ppid)) = holders.iter().find(|(_, ppid)| *ppid != 1 && *ppid != me) {
            bail!(
                "this tailnet is already running in another Tailfuse (tailscaled pid {pid}, \
                 started by pid {ppid}: the Tailfuse app or a `tailfuse up`). Use that one, \
                 or quit it first"
            );
        }
        let pids: Vec<i32> = holders
            .iter()
            .filter(|(_, ppid)| *ppid == 1)
            .map(|(pid, _)| *pid)
            .collect();
        if pids.is_empty() {
            return Ok(());
        }
        tracing::warn!(
            "stopping leftover tailscaled for {}: {pids:?}",
            socket.display()
        );
        for pid in &pids {
            let _ = Command::new("kill").arg(pid.to_string()).status().await;
        }
        // Give them a moment to release the state directory.
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let alive = Command::new("kill")
                .args(["-0", &pids[0].to_string()])
                .status()
                .await
                .map(|s| s.success())
                .unwrap_or(false);
            if !alive {
                break;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = socket;
    Ok(())
}

/// True when a `ps` command line runs with exactly this `--socket` value (the
/// path is followed by a space or ends the line, so `a.sock` never matches
/// `a.sock2`).
#[cfg_attr(not(unix), allow(dead_code))]
fn orphan_matches(line: &str, needle: &str) -> bool {
    line.match_indices(needle)
        .any(|(i, _)| matches!(line[i + needle.len()..].chars().next(), None | Some(' ')))
}

/// Run `tailscale --socket <sock> <args>`, returning stdout on success.
pub async fn tailscale_cli(socket: &Path, args: &[&str]) -> Result<String> {
    let bin = find_tailscale().context("tailscale CLI not found")?;
    let out = Command::new(bin)
        .arg("--socket")
        .arg(socket)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .context("running tailscale CLI")?;
    if !out.status.success() {
        bail!(
            "tailscale {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Run the real `tailscale` CLI against one profile's node with the terminal
/// attached (prompts, progress, file transfers, `web`), returning its exit code.
/// This is how every Tailscale subcommand works against a Tailfuse profile.
pub fn tailscale_exec(profile: &str, args: &[String]) -> Result<i32> {
    let socket = config::profile_socket(profile);
    if !socket.exists() {
        bail!("profile {profile:?} is not running — start `tailfuse up` first");
    }
    let bin = find_tailscale().context("tailscale CLI not found")?;
    let status = std::process::Command::new(bin)
        .arg("--socket")
        .arg(&socket)
        .args(args)
        .status()
        .context("running tailscale CLI")?;
    Ok(status.code().unwrap_or(1))
}

/// The MagicDNS suffix of the tailnet the official Tailscale client on this
/// machine is logged into (e.g. `tail8e2dc7.ts.net`), or None when the client
/// is not installed, running or logged in. Used by `profile import`.
pub async fn detect_official_tailnet_suffix() -> Option<String> {
    let bin = find_system_tailscale()?;
    let out = Command::new(bin)
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    #[derive(Deserialize)]
    struct St {
        #[serde(rename = "CurrentTailnet")]
        current: Option<Tn>,
        #[serde(rename = "MagicDNSSuffix")]
        magic: Option<String>,
    }
    #[derive(Deserialize)]
    struct Tn {
        #[serde(rename = "MagicDNSSuffix")]
        magic: Option<String>,
    }
    let st: St = serde_json::from_slice(&out.stdout).ok()?;
    st.current.and_then(|t| t.magic).or(st.magic)
}
/// The official Tailscale client on this machine, when it is connected.
#[derive(Debug, Clone, Default)]
pub struct OfficialTailscale {
    /// The tailnet's display name, e.g. `example.com`.
    pub tailnet: String,
    /// MagicDNS suffix without the leading dot.
    pub suffix: String,
    /// The login it is signed in with.
    pub account: String,
}

/// `Some` while the official Tailscale client is installed and connected.
pub async fn official_tailscale() -> Option<OfficialTailscale> {
    let bin = find_system_tailscale()?;
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        Command::new(bin)
            .args(["status", "--json"])
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let st: LoginStatus = serde_json::from_str(&text).ok()?;
    if st.backend_state.as_deref() != Some("Running") {
        return None;
    }
    Some(OfficialTailscale {
        tailnet: st
            .current
            .as_ref()
            .and_then(|t| t.name.clone())
            .unwrap_or_default(),
        suffix: st
            .current
            .and_then(|t| t.magic)
            .or(st.magic)
            .unwrap_or_default(),
        account: account_from_status(&text),
    })
}

/// Connect (`up`) or disconnect (`down`) one running profile's node. The
/// choice is kept by tailscaled, so it survives a restart of Tailfuse.
pub async fn set_connected(name: &str, on: bool) -> Result<()> {
    let socket = config::profile_socket(name);
    if !socket.exists() {
        bail!("{name} is not running; turn Tailfuse on first");
    }
    let args: &[&str] = if on {
        &["up", "--accept-dns=false"]
    } else {
        &["down"]
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        tailscale_cli(&socket, args),
    )
    .await
    .context("Tailscale took too long to answer")??;
    Ok(())
}

/// Disconnect the official Tailscale client (`tailscale down`). It stays
/// signed in and can be reconnected from its own menu.
pub async fn official_tailscale_disconnect() -> Result<()> {
    let bin = find_system_tailscale().context("tailscale CLI not found")?;
    let out = Command::new(bin)
        .arg("down")
        .stdin(Stdio::null())
        .output()
        .await
        .context("running tailscale down")?;
    if !out.status.success() {
        bail!(
            "Tailscale would not disconnect: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Begin authenticating a profile. Returns `None` when the profile used an
/// auth key (already done), `Some(url)` for interactive login — the caller
/// shows/opens the URL and then calls [`login_wait`].
pub async fn login_start(cfg: &config::Config, name: &str) -> Result<Option<String>> {
    let prof = cfg
        .profiles
        .get(name)
        .with_context(|| format!("no such profile {name:?}"))?;
    let socket = config::profile_socket(name);
    if !socket.exists() {
        bail!("profile {name:?} is not running — start `tailfuse up` first");
    }
    if !prof.auth_key.is_empty() {
        let tags = format!("--advertise-tags={}", prof.advertise_tags.join(","));
        let mut args = vec!["up", "--auth-key", &prof.auth_key, "--accept-dns=false"];
        if !prof.advertise_tags.is_empty() {
            args.push(&tags);
        }
        tailscale_cli(&socket, &args).await?;
        return Ok(None);
    }
    begin_browser_login(&socket).await
}

/// What `tailscale status --json` says about a login in progress.
#[derive(Debug, Deserialize, Default)]
struct LoginStatus {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "AuthURL")]
    auth_url: Option<String>,
    #[serde(rename = "CurrentTailnet")]
    current: Option<TailnetJson>,
    #[serde(rename = "MagicDNSSuffix")]
    magic: Option<String>,
    #[serde(rename = "Health")]
    health: Option<Vec<String>>,
    #[serde(skip)]
    account: String,
}

#[derive(Debug, Deserialize)]
struct TailnetJson {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "MagicDNSSuffix")]
    magic: Option<String>,
}

async fn login_status(socket: &Path) -> Option<LoginStatus> {
    let text = tailscale_cli(socket, &["status", "--json"]).await.ok()?;
    let mut st: LoginStatus = serde_json::from_str(&text).ok()?;
    st.account = account_from_status(&text);
    Some(st)
}

/// Ask the daemon on `socket` for an interactive login and return the page to
/// open in a browser (`None` when it is already signed in). `tailscale login`
/// stays in the foreground until the browser step is done, so it is left
/// running on its own and the link is read from the daemon's status instead.
async fn begin_browser_login(socket: &Path) -> Result<Option<String>> {
    let bin = find_tailscale().context("tailscale CLI not found")?;
    Command::new(bin)
        .arg("--socket")
        .arg(socket)
        .args(["login", "--accept-dns=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("running tailscale login")?;
    for _ in 0..60 {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        if let Some(st) = login_status(socket).await {
            if st.backend_state.as_deref() == Some("Running") {
                return Ok(None);
            }
            if let Some(url) = st.auth_url.filter(|u| !u.is_empty()) {
                return Ok(Some(url));
            }
        }
    }
    bail!("Tailscale did not offer a sign-in page")
}

/// State slot used while signing in to a tailnet that has no profile yet.
const SIGNIN_SLOT: &str = "signin-pending";

/// A tailnet being signed in to before it has a profile: its own throwaway
/// tailscaled, which lets the browser login say which tailnet this is.
pub struct NewTailnet {
    child: Child,
    socket: PathBuf,
    /// Running with Tailscale's logging allowed (the tailnet asked for it).
    logs: bool,
    /// The page to open in a browser.
    pub url: Option<String>,
}

/// The tailnet a finished sign-in landed in.
#[derive(Debug, Clone)]
pub struct SignedIn {
    /// MagicDNS suffix without the leading dot, e.g. `tail8e2dc7.ts.net`.
    pub suffix: String,
    /// The tailnet's display name, e.g. `example.com`; may be empty.
    pub tailnet: String,
    /// The login used, e.g. `someone@example.com`; may be empty.
    pub account: String,
    /// The tailnet requires Tailscale's logging to stay on.
    pub needs_logs: bool,
}

/// Start the throwaway tailscaled for a sign-in and wait for its socket.
async fn spawn_signin_daemon(allow_logs: bool) -> Result<Child> {
    let tailscaled = find_tailscaled().context(
        "tailscaled not found — reinstall Tailfuse to restore its bundled runtime, or set TAILSCALED_PATH",
    )?;
    let state_dir = config::profile_state_dir(SIGNIN_SLOT);
    let socket = config::profile_socket(SIGNIN_SLOT);
    config::ensure_private_dir(&state_dir)?;
    if socket.exists() {
        let _ = std::fs::remove_file(&socket);
    }
    let log_path = config::state_dir().join(format!("{SIGNIN_SLOT}.log"));
    let log_file = config::private_log(&log_path)?;
    let err_file = log_file.try_clone()?;
    let mut cmd = Command::new(&tailscaled);
    cmd.args([
        "--tun=userspace-networking".as_ref(),
        OsStr::new("--statedir"),
        state_dir.as_os_str(),
        OsStr::new("--socket"),
        socket.as_os_str(),
    ]);
    if !allow_logs {
        cmd.arg("--no-logs-no-support");
    }
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(err_file))
        .kill_on_drop(true)
        .spawn()
        .context("starting tailscaled for the sign-in")?;
    // The socket appears a moment after the daemon starts.
    for _ in 0..50 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    Ok(child)
}

/// Start signing in to a tailnet that is not configured yet.
pub async fn new_tailnet_start() -> Result<NewTailnet> {
    let _ = std::fs::remove_dir_all(config::profile_state_dir(SIGNIN_SLOT));
    let child = spawn_signin_daemon(false).await?;
    let socket = config::profile_socket(SIGNIN_SLOT);
    let url = begin_browser_login(&socket).await?;
    Ok(NewTailnet {
        child,
        socket,
        logs: false,
        url,
    })
}

impl NewTailnet {
    /// Wait for the browser step (about five minutes at most), report which
    /// tailnet it was, and stop the throwaway daemon. Its state stays on disk
    /// for [`adopt_signin_state`].
    pub async fn finish(mut self) -> Result<SignedIn> {
        let mut found = None;
        for _ in 0..150 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let Some(st) = login_status(&self.socket).await else {
                continue;
            };
            // Some tailnets refuse a node whose Tailscale logging is off: the
            // login is done, so carry on with the same state, logging allowed.
            if !self.logs
                && st
                    .health
                    .iter()
                    .flatten()
                    .any(|h| h.contains(LOGGING_REQUIRED))
            {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
                self.child = spawn_signin_daemon(true).await?;
                self.logs = true;
                continue;
            }
            let state = st.backend_state.as_deref().unwrap_or_default();
            let suffix = st
                .current
                .as_ref()
                .and_then(|t| t.magic.clone())
                .or(st.magic.clone())
                .filter(|s| !s.is_empty());
            // Signed in but not connected (it was held back before): connect it.
            if state == "Stopped" && suffix.is_some() {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    tailscale_cli(&self.socket, &["up", "--accept-dns=false"]),
                )
                .await;
                continue;
            }
            if state == "Running" {
                if let Some(suffix) = suffix {
                    found = Some(SignedIn {
                        suffix: suffix.trim_matches('.').to_lowercase(),
                        tailnet: st.current.and_then(|t| t.name).unwrap_or_default(),
                        account: st.account,
                        needs_logs: self.logs,
                    });
                    break;
                }
            }
        }
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
        let _ = std::fs::remove_file(&self.socket);
        found.context("the sign-in was not finished in time")
    }
}

/// Hand the signed-in state over to the profile called `name`, so that
/// profile starts already authenticated.
pub fn adopt_signin_state(name: &str) -> Result<()> {
    let from = config::profile_state_dir(SIGNIN_SLOT);
    let to = config::profile_state_dir(name);
    let _ = std::fs::remove_dir_all(&to);
    std::fs::rename(&from, &to).with_context(|| format!("saving the sign-in for {name:?}"))
}

/// Throw away a sign-in that will not be used.
pub fn discard_signin_state() {
    let _ = std::fs::remove_dir_all(config::profile_state_dir(SIGNIN_SLOT));
}

/// The MagicDNS suffix (`mammut-boa.ts.net`) of the tailnet a `tailscaled.state`
/// is signed in to, or None when it holds no login.
fn signed_in_suffix(state: &[u8]) -> Option<String> {
    use base64::Engine;
    let v: serde_json::Value = serde_json::from_slice(state).ok()?;
    let profiles = base64::engine::general_purpose::STANDARD
        .decode(v["_profiles"].as_str()?)
        .ok()?;
    let profiles: serde_json::Value = serde_json::from_slice(&profiles).ok()?;
    profiles.as_object()?.values().find_map(|p| {
        p["NetworkProfile"]["MagicDNSName"]
            .as_str()
            .map(|s| s.trim_matches('.').to_lowercase())
            .filter(|s| !s.is_empty())
    })
}

/// The profile a finished sign-in left in signin-pending belongs to: the one
/// that owns its tailnet's suffix and has no login of its own. None leaves it.
fn stranded_owner(
    cfg: &config::Config,
    pending: &[u8],
    own_state: impl Fn(&str) -> Option<Vec<u8>>,
) -> Option<String> {
    let suffix = format!(".{}", signed_in_suffix(pending)?);
    cfg.profiles
        .iter()
        .find(|(_, p)| p.suffixes.iter().any(|s| s.eq_ignore_ascii_case(&suffix)))
        .map(|(name, _)| name.clone())
        .filter(|name| own_state(name).and_then(|b| signed_in_suffix(&b)).is_none())
}

/// At launch, before anything starts: a sign-in that finished but was never
/// handed to its profile (an app that ended between saving the config and
/// adopting it, before 0.1.45) goes to the profile that owns its tailnet, so
/// that tailnet does not ask for a sign-in again. Answers the profile's name.
pub fn recover_stranded_signin(cfg: &config::Config) -> Option<String> {
    let dir = config::profile_state_dir(SIGNIN_SLOT);
    let pending = std::fs::read(dir.join("tailscaled.state")).ok()?;
    let name = stranded_owner(cfg, &pending, |n| {
        std::fs::read(config::profile_state_dir(n).join("tailscaled.state")).ok()
    })?;
    adopt_signin_state(&name).ok()?;
    tracing::info!(profile = name, "recovered a sign-in left in {SIGNIN_SLOT}");
    Some(name)
}

/// Poll until the profile finishes authenticating (or ~8 minutes pass).
pub async fn login_wait(name: &str) -> Result<()> {
    let socket = config::profile_socket(name);
    for _ in 0..240 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Ok(text) = tailscale_cli(&socket, &["status", "--json"]).await {
            if let Ok(st) = serde_json::from_str::<StatusJson>(&text) {
                if st.backend_state.as_deref() == Some("Running") {
                    return Ok(());
                }
            }
        }
    }
    bail!("timed out waiting for authentication")
}

/// Convenience: start + wait, returning the URL when interactive.
pub async fn login(cfg: &config::Config, name: &str) -> Result<Option<String>> {
    let url = login_start(cfg, name).await?;
    if url.is_some() {
        login_wait(name).await?;
    }
    Ok(url)
}

/// The `tailscale set` flags a profile manages. Booleans are always sent so that
/// turning an option off in the config really turns it off; strings and lists
/// are sent only when set, so an unconfigured profile leaves them alone.
pub fn pref_flags(prof: &config::Profile) -> Vec<String> {
    let mut f = vec![
        format!("--advertise-exit-node={}", prof.advertise_exit_node),
        format!(
            "--exit-node-allow-lan-access={}",
            prof.exit_node_allow_lan_access
        ),
        format!("--shields-up={}", prof.shields_up),
        format!("--ssh={}", prof.ssh),
    ];
    if !prof.hostname.is_empty() {
        f.push(format!("--hostname={}", prof.hostname));
    }
    // Routes are replaced as a set; clearing them needs the flag with no value.
    f.push(format!(
        "--advertise-routes={}",
        prof.advertise_routes.join(",")
    ));
    f
}

/// The `tailscale serve|funnel` invocations for a profile's published services.
pub fn serve_commands(prof: &config::Profile) -> Vec<Vec<String>> {
    prof.serve
        .iter()
        .map(|e| {
            let kind = if e.funnel { "funnel" } else { "serve" };
            let mut c = vec![kind.to_string(), "--bg".to_string()];
            match e.target.split_once("://").map(|(s, _)| s) {
                Some("tcp") => c.push(format!("--tcp={}", e.port)),
                Some("tls-terminated-tcp") => c.push(format!("--tls-terminated-tcp={}", e.port)),
                _ => c.push(format!("--https={}", e.port)),
            }
            c.push(e.target.clone());
            c
        })
        .collect()
}

/// Apply a profile's settings to its running node now (no restart needed).
pub async fn apply_prefs(name: &str, prof: &config::Profile) -> Result<()> {
    let socket = config::profile_socket(name);
    if !socket.exists() {
        return Ok(()); // not running: applied when it starts
    }
    apply_profile_prefs(name, prof, &socket).await
}

/// Run one `tailscale` subcommand against a profile's node and return its output.
pub async fn tailscale_run(name: &str, args: &[String]) -> Result<String> {
    let socket = config::profile_socket(name);
    if !socket.exists() {
        bail!("{name} is not running; turn Tailfuse on first");
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        tailscale_cli(&socket, &refs),
    )
    .await
    .context("Tailscale took too long to answer")?
}

/// Best-effort application of the profile's settings on an already-auth'd node.
async fn apply_profile_prefs(name: &str, prof: &config::Profile, socket: &Path) -> Result<()> {
    let mut set = vec!["set".to_string()];
    set.extend(pref_flags(prof));
    let refs: Vec<&str> = set.iter().map(String::as_str).collect();
    if let Err(e) = tailscale_cli(socket, &refs).await {
        // e.g. --ssh is refused on macOS and Windows; keep the other settings.
        tracing::warn!(
            profile = name,
            "tailscale set failed: {e:#}; retrying without ssh"
        );
        let retry: Vec<&str> = refs
            .iter()
            .copied()
            .filter(|a| !a.starts_with("--ssh"))
            .collect();
        let _ = tailscale_cli(socket, &retry).await;
    }
    if !prof.serve.is_empty() {
        let _ = tailscale_cli(socket, &["serve", "reset"]).await;
        for cmd in serve_commands(prof) {
            let refs: Vec<&str> = cmd.iter().map(String::as_str).collect();
            if let Err(e) = tailscale_cli(socket, &refs).await {
                tracing::warn!(profile = name, ?cmd, "serve failed: {e:#}");
            }
        }
    }
    if prof.accept_routes {
        let _ = tailscale_cli(socket, &["set", "--accept-routes"]).await;
    }
    if !prof.exit_node.is_empty() {
        // Resolve the peer name to an IP via status, then set exit node.
        if let Ok(text) = tailscale_cli(socket, &["status", "--json"]).await {
            #[derive(Deserialize)]
            struct St {
                #[serde(rename = "Peer")]
                peer: Option<BTreeMap<String, PeerJson>>,
            }
            #[derive(Deserialize)]
            struct PeerJson {
                #[serde(rename = "HostName")]
                hostname: Option<String>,
                #[serde(rename = "TailscaleIPs")]
                ips: Option<Vec<String>>,
            }
            if let Ok(st) = serde_json::from_str::<St>(&text) {
                let want = prof.exit_node.to_lowercase();
                for (_, p) in st.peer.unwrap_or_default() {
                    let hn = p.hostname.unwrap_or_default().to_lowercase();
                    if hn == want || hn.starts_with(&format!("{want}.")) {
                        if let Some(ip) = p.ips.and_then(|v| v.into_iter().next()) {
                            let _ = tailscale_cli(socket, &["set", "--exit-node", &ip]).await;
                            tracing::info!(profile = name, %ip, "exit node set");
                        }
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod pref_tests {
    use super::{pref_flags, serve_commands};
    use crate::config::{Profile, ServeEntry};

    #[test]
    fn flags_are_declarative_for_booleans_and_routes() {
        let mut p = Profile::default();
        let f = pref_flags(&p);
        assert!(f.contains(&"--advertise-exit-node=false".to_string()));
        assert!(f.contains(&"--advertise-routes=".to_string()));
        assert!(!f.iter().any(|a| a.starts_with("--hostname")));
        p.advertise_routes = vec!["10.0.0.0/24".into(), "192.168.1.0/24".into()];
        p.hostname = "edge".into();
        p.ssh = true;
        let f = pref_flags(&p);
        assert!(f.contains(&"--advertise-routes=10.0.0.0/24,192.168.1.0/24".to_string()));
        assert!(f.contains(&"--hostname=edge".to_string()));
        assert!(f.contains(&"--ssh=true".to_string()));
    }

    #[test]
    fn serve_and_funnel_commands() {
        let p = Profile {
            serve: vec![
                ServeEntry {
                    port: 443,
                    target: "http://localhost:3000".into(),
                    funnel: true,
                },
                ServeEntry {
                    port: 2222,
                    target: "tcp://localhost:22".into(),
                    funnel: false,
                },
            ],
            ..Default::default()
        };
        let c = serve_commands(&p);
        assert_eq!(
            c[0],
            ["funnel", "--bg", "--https=443", "http://localhost:3000"]
        );
        assert_eq!(c[1], ["serve", "--bg", "--tcp=2222", "tcp://localhost:22"]);
    }
}

#[cfg(test)]
mod binary_tests {
    use super::binary_next_to;

    #[test]
    fn finds_only_a_real_sidecar_file() {
        let root = std::env::temp_dir().join(format!(
            "tailfuse-sidecar-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let exe = root.join(format!("tailfuse{}", std::env::consts::EXE_SUFFIX));
        assert!(binary_next_to(&exe, "tailscale").is_none());
        let sidecar = root.join(format!("tailscale{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&sidecar, b"test").unwrap();
        assert_eq!(binary_next_to(&exe, "tailscale"), Some(sidecar));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod stranded_tests {
    use super::{signed_in_suffix, stranded_owner};
    use base64::Engine;

    fn state(magic: &str) -> Vec<u8> {
        let profiles =
            serde_json::json!({"e825": {"Name": "a@b", "NetworkProfile": {"MagicDNSName": magic}}});
        let b64 = base64::engine::general_purpose::STANDARD.encode(profiles.to_string());
        serde_json::json!({"_profiles": b64, "_machinekey": "x"})
            .to_string()
            .into_bytes()
    }

    fn cfg() -> crate::config::Config {
        let mut c = crate::config::Config::default();
        for (n, s) in [
            ("ailio", ".tail8e2dc7.ts.net"),
            ("ideasforchange", ".mammut-boa.ts.net"),
        ] {
            c.profiles.insert(
                n.into(),
                crate::config::Profile {
                    suffixes: vec![s.into()],
                    ..Default::default()
                },
            );
        }
        c
    }

    #[test]
    fn reads_the_tailnet_a_state_is_signed_in_to() {
        assert_eq!(
            signed_in_suffix(&state("mammut-boa.ts.net.")).as_deref(),
            Some("mammut-boa.ts.net")
        );
        assert_eq!(signed_in_suffix(b"{}"), None);
        assert_eq!(signed_in_suffix(b"not json"), None);
    }

    #[test]
    fn goes_to_the_owner_only_when_it_has_no_login() {
        // 2026-12-12: ideasforchange listed, its login left in signin-pending.
        let pending = state("mammut-boa.ts.net");
        assert_eq!(
            stranded_owner(&cfg(), &pending, |_| Some(b"{}".to_vec())).as_deref(),
            Some("ideasforchange")
        );
        assert_eq!(
            stranded_owner(&cfg(), &pending, |_| None).as_deref(),
            Some("ideasforchange")
        );
        // A profile signed in already keeps its own login.
        assert_eq!(
            stranded_owner(&cfg(), &pending, |_| Some(state("mammut-boa.ts.net"))),
            None
        );
        // A tailnet no profile owns is left alone.
        assert_eq!(
            stranded_owner(&cfg(), &state("other.ts.net"), |_| None),
            None
        );
        assert_eq!(stranded_owner(&cfg(), b"{}", |_| None), None);
    }
}

#[cfg(test)]
mod orphan_tests {
    use super::{orphan_matches, socket_holders};
    use std::path::Path;

    #[test]
    fn holders_carry_their_parent() {
        // 2026-12-12: the app (70472) held ailio; a `tailfuse up` must see it as
        // live, not as an orphan, and so leave its socket alone.
        let ps = "73847 70472 /A/tailscaled --tun=userspace-networking --socket /x/ailio.sock --socks5-server 127.0.0.1:43101\n\
                  66801     1 /A/tailscaled --socket /x/ailio.sock\n\
                  70000 70472 /A/tailscaled --socket /x/other.sock\n\
                  70473 70472 /bin/sh -c tailfuse-watchdog 70472 73847";
        assert_eq!(
            socket_holders(ps, Path::new("/x/ailio.sock")),
            vec![(73847, 70472), (66801, 1)]
        );
    }

    #[test]
    fn matches_only_the_exact_socket() {
        let line = "66801 /opt/homebrew/bin/tailscaled --tun=userspace-networking --statedir /x/profiles/ailio --socket /x/ailio.sock --socks5-server 127.0.0.1:43101";
        assert!(orphan_matches(line, "--socket /x/ailio.sock"));
        assert!(!orphan_matches(line, "--socket /x/ail"));
        assert!(!orphan_matches(line, "--socket /x/change.sock"));
        assert!(orphan_matches(
            "1 tailscaled --socket /x/a.sock",
            "--socket /x/a.sock"
        ));
    }
}

#[cfg(test)]
mod learn_tests {
    use super::{initial_learning_complete, online_peer_ips, served_domains};
    use crate::config::{Config, Profile};

    #[test]
    fn domains_skip_ts_net_and_keep_split_and_search() {
        let text = "=== MagicDNS configuration ===\n\nSplit DNS Routes:\n  - ts.net.                        -> 199.247.155.53\n  - ailio.dev.                     -> 100.100.100.100\n\nSearch Domains:\n  - tail8e2dc7.ts.net\n  - corp.example\n\n=== System DNS configuration ===\n\nSearch domains:\n  - localdomain\n";
        assert_eq!(
            served_domains(text),
            vec!["ailio.dev", "tail8e2dc7.ts.net", "corp.example"]
        );
    }

    #[test]
    fn initial_learning_waits_for_every_connected_tailnet() {
        let mut cfg = Config::default();
        cfg.profiles.insert("one".into(), Profile::default());
        cfg.profiles.insert("two".into(), Profile::default());
        let one = vec![(
            "one".to_string(),
            Vec::new(),
            vec!["one.example".to_string()],
        )];
        assert!(!initial_learning_complete(&cfg, &one));

        let mut all = one.clone();
        all.push((
            "two".to_string(),
            Vec::new(),
            vec!["two.example".to_string()],
        ));
        assert!(initial_learning_complete(&cfg, &all));

        cfg.profiles.get_mut("two").unwrap().connected = false;
        assert!(initial_learning_complete(&cfg, &one));
    }

    #[test]
    fn only_online_peers_count() {
        let text = r#"{"Peer":{"a":{"Online":true,"TailscaleIPs":["100.74.194.18","fd7a:115c:a1e0::1"]},"b":{"Online":false,"TailscaleIPs":["100.70.0.9"]}}}"#;
        let ips: Vec<String> = online_peer_ips(text)
            .iter()
            .map(|i| i.to_string())
            .collect();
        assert_eq!(ips, vec!["100.74.194.18", "fd7a:115c:a1e0::1"]);
    }
}
