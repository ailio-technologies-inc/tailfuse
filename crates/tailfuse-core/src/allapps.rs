//! What the Mac app last heard from the "Every app" tunnel, for `tailfuse status`.
//!
//! The tunnel's engine runs in a system extension that only the app can reach. The app records
//! the part of its state the CLI reports in `all-apps-status.json` beside the config: when it
//! changes, and at least once a minute while the app runs. The mode itself is the app's
//! `all-apps.json` (`{"on": true}`) in the same folder.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The app's own Tailscale state for each tailnet that has one (its tailscaled's
/// `profiles/<name>/tailscaled.state`), base64, by profile name: what the app hands the tunnel
/// with its setup when all-apps mode turns on, so each tailnet carries on signed in rather than
/// asking for a new sign-in (engines/mobile import_setup's `states`). Read with the app's own
/// nodes stopped, so no file is mid-write.
pub fn node_states(cfg: &crate::config::Config) -> std::collections::BTreeMap<String, String> {
    node_states_in(cfg, crate::config::profile_state_dir)
}

fn node_states_in(
    cfg: &crate::config::Config,
    dir: impl Fn(&str) -> PathBuf,
) -> std::collections::BTreeMap<String, String> {
    use base64::Engine;
    cfg.profiles
        .keys()
        .filter_map(|name| {
            let b = std::fs::read(dir(name).join("tailscaled.state")).ok()?;
            (!b.is_empty() && b.len() <= 1 << 20).then(|| {
                (
                    name.clone(),
                    base64::engine::general_purpose::STANDARD.encode(b),
                )
            })
        })
        .collect()
}

/// How old a record may be and still be reported as the tunnel's present state.
pub const FRESH: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    /// The tunnel is connected and its packets run.
    #[serde(default)]
    pub active: bool,
    /// Who holds the Tailscale ranges (100.64.0.0/10, fd7a:115c:a1e0::/48) instead of the
    /// tunnel, e.g. "utun6 (the Tailscale app)"; empty when the tunnel does. While set the
    /// tunnel is in synthetic-only mode.
    #[serde(default)]
    pub range_holder: String,
    /// Seconds since the epoch when the app wrote this.
    #[serde(default)]
    pub updated: u64,
    /// The tunnel's tailnets, as its engine reported them.
    #[serde(default)]
    pub profiles: Vec<ProfileLine>,
}

/// One of the tunnel's tailnets, for `tailfuse status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileLine {
    pub name: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub needs_login: bool,
    #[serde(default)]
    pub hostname: String,
    #[serde(default)]
    pub ips: Vec<String>,
    #[serde(default)]
    pub error: String,
}

impl ProfileLine {
    /// The STATE column of `tailfuse status`.
    pub fn state(&self) -> String {
        if !self.error.is_empty() {
            format!("error: {}", self.error)
        } else if self.online {
            "online".into()
        } else if self.paused {
            "off".into()
        } else if self.needs_login {
            "logged out".into()
        } else {
            "connecting".into()
        }
    }
}

impl Status {
    /// From the engine's `state` (engines/mobile/API.md).
    pub fn from_engine(state: &serde_json::Value) -> Self {
        Status {
            active: state["all_apps_active"].as_bool().unwrap_or(false),
            range_holder: state["all_apps_range_holder"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            updated: now(),
            profiles: state["profiles"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|p| {
                    let s = |k: &str| p[k].as_str().unwrap_or("").to_string();
                    let b = |k: &str| p[k].as_bool().unwrap_or(false);
                    ProfileLine {
                        name: s("name"),
                        online: b("online"),
                        paused: b("paused"),
                        needs_login: b("needs_login"),
                        hostname: s("hostname"),
                        ips: p["ips"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect(),
                        error: s("error"),
                    }
                })
                .collect(),
        }
    }

    /// Recent enough to describe the tunnel now.
    pub fn fresh(&self) -> bool {
        now().saturating_sub(self.updated) <= FRESH.as_secs()
    }

    /// The line `tailfuse status` and the app show while the ranges are someone else's.
    pub fn synthetic_only_note(&self) -> Option<String> {
        if self.range_holder.is_empty() {
            return None;
        }
        Some(format!(
            "\"Every app\" is in synthetic-only mode because {} holds the Tailscale range: names \
             get 198.18.x addresses, and each tailnet device gets its own route past it, so \
             names, 100.x addresses and public names that point at them all work. An address \
             two tailnets share goes to the other client.",
            self.range_holder
        ))
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn status_file(cfg_path: &Path) -> PathBuf {
    cfg_path.with_file_name("all-apps-status.json")
}

/// The app's saved choice of "Every app" mode.
pub fn chosen(cfg_path: &Path) -> bool {
    std::fs::read(cfg_path.with_file_name("all-apps.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["on"].as_bool())
        .unwrap_or(false)
}

pub fn read(cfg_path: &Path) -> Option<Status> {
    let b = std::fs::read(status_file(cfg_path)).ok()?;
    serde_json::from_slice(&b).ok()
}

pub fn write(cfg_path: &Path, s: &Status) -> std::io::Result<()> {
    let body = serde_json::to_vec(s).map_err(std::io::Error::other)?;
    let tmp = status_file(cfg_path).with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(tmp, status_file(cfg_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_engine_and_note() {
        let st = Status::from_engine(&serde_json::json!({
            "all_apps_active": true,
            "all_apps_range_holder": "utun6 (the Tailscale app)",
            "profiles": [
                {"name": "ailio", "online": true, "hostname": "mbp", "ips": ["100.67.227.20"]},
                {"name": "home", "paused": true},
                {"name": "work", "needs_login": true},
            ],
        }));
        assert!(st.active && st.fresh());
        let states: Vec<_> = st.profiles.iter().map(|p| p.state()).collect();
        assert_eq!(states, ["online", "off", "logged out"]);
        assert_eq!(st.profiles[0].ips, ["100.67.227.20"]);
        let note = st.synthetic_only_note().unwrap();
        assert!(note.contains("synthetic-only mode because utun6 (the Tailscale app) holds"));
        assert!(note.contains("each tailnet device gets its own route past it"));
        assert_eq!(
            Status::from_engine(&serde_json::json!({})).synthetic_only_note(),
            None
        );
    }

    #[test]
    fn roundtrip_and_staleness() {
        let dir = std::env::temp_dir().join(format!("tf-aa-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.yaml");
        assert!(!chosen(&cfg) && read(&cfg).is_none());
        std::fs::write(dir.join("all-apps.json"), br#"{"on":true}"#).unwrap();
        assert!(chosen(&cfg));
        let mut st = Status {
            active: true,
            range_holder: "utun3".into(),
            updated: now(),
            profiles: vec![],
        };
        write(&cfg, &st).unwrap();
        assert_eq!(read(&cfg), Some(st.clone()));
        st.updated = now() - FRESH.as_secs() - 1;
        assert!(!st.fresh());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn node_states_carry_each_signed_in_tailnet() {
        use base64::Engine;
        let tmp = std::env::temp_dir().join(format!("tf-node-states-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let mut cfg = crate::config::Config::default();
        for n in ["work", "home"] {
            cfg.profiles.insert(n.into(), Default::default());
        }
        std::fs::create_dir_all(tmp.as_path().join("work")).unwrap();
        std::fs::write(
            tmp.as_path().join("work/tailscaled.state"),
            b"{\"_machinekey\":\"\"}",
        )
        .unwrap();
        let got = node_states_in(&cfg, |n| tmp.as_path().join(n));
        assert_eq!(got.len(), 1, "{got:?}");
        let b = base64::engine::general_purpose::STANDARD
            .decode(&got["work"])
            .unwrap();
        assert_eq!(b, b"{\"_machinekey\":\"\"}");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
