//! Startup-only, probe-driven macOS Application Firewall diagnostics.

use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Duration;

use serde::Serialize;

const PROBE_BUDGET: Duration = Duration::from_secs(2);
const TOOL_BUDGET: Duration = Duration::from_secs(2);
const FIREWALL: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";

/// Remediation for the stale Application Firewall association seen after rebuilds.
pub const REMEDIATION: &str = "A stale application-firewall entry can hold inbound flows even when socketfilterfw says permitted. In System Settings > Network > Firewall > Options, remove and re-add the installed pij-rs, then allow incoming connections. MDM may lock these settings; ask IT to refresh the application rule. Keep a stable signing identity for subsequent installs. See docs/how/pij-federation.md.";

/// An HTTP response proves the listener answered; diagnostics never decide this.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub enum Probe {
    /// Any HTTP status, including 401, establishes that the local handler answered.
    Answered {
        /// HTTP response status.
        http_status: u16,
    },
    /// No HTTP response arrived within the budget.
    Failed {
        /// Connection, timeout, or address-selection failure.
        reason: String,
    },
    /// There is no applicable non-loopback listener, or this is not macOS.
    Skipped {
        /// Why the probe was not applicable.
        reason: String,
    },
}

/// Read-only firewall/signature metadata plus the independent HTTP verdict.
#[derive(Debug, Serialize)]
pub struct Report {
    /// Bound listener address, when active.
    pub bound: Option<SocketAddr>,
    /// Concrete non-loopback address actually probed (also for wildcard binds).
    pub target: Option<SocketAddr>,
    /// The sole reachability verdict.
    pub probe: Probe,
    /// Diagnostic-only OS command outputs, never an all-clear.
    pub diagnostics: Vec<String>,
}

impl Report {
    /// Whether a real attempt failed, not merely an inapplicable check.
    pub fn failed(&self) -> bool {
        matches!(self.probe, Probe::Failed { .. })
    }

    /// Shared human output for startup logs, the alert, and `doctor firewall`.
    pub fn message(&self) -> String {
        let verdict = match &self.probe {
            Probe::Answered { http_status } => format!(
                "answered HTTP {http_status}; local self-probe only, not proof of a peer's inbound route"
            ),
            Probe::Failed { reason } => {
                format!("FAILED: {reason}. Loopback remains available. {REMEDIATION}")
            }
            Probe::Skipped { reason } => format!("not checked: {reason}"),
        };
        format!(
            "firewall preflight {:?} (target {:?}): {verdict}\nDiagnostic only: {}",
            self.bound,
            self.target,
            self.diagnostics.join("; ")
        )
    }
}

fn select_target(
    bound: SocketAddr,
    candidates: impl Iterator<Item = IpAddr>,
) -> Option<SocketAddr> {
    if !bound.ip().is_unspecified() {
        return (!bound.ip().is_loopback()).then_some(bound);
    }
    candidates
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .filter(|ip| ip.is_ipv4() == bound.is_ipv4())
        .filter(|ip| !matches!(ip, IpAddr::V6(v6) if v6.is_unicast_link_local()))
        .min_by_key(|ip| !match ip {
            IpAddr::V4(v4) => {
                let [first, second, ..] = v4.octets();
                first == 100 && second & 0xc0 == 64
            }
            IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
        })
        .map(|ip| SocketAddr::new(ip, bound.port()))
}

fn target(bound: SocketAddr) -> Option<SocketAddr> {
    if !bound.ip().is_unspecified() {
        return select_target(bound, std::iter::empty());
    }
    #[cfg(target_os = "macos")]
    {
        let interfaces = nix::ifaddrs::getifaddrs().ok()?;
        let ips = interfaces.filter_map(|interface| {
            if !interface
                .flags
                .contains(nix::net::if_::InterfaceFlags::IFF_UP)
            {
                return None;
            }
            let address = interface.address?;
            address
                .as_sockaddr_in()
                .map(|address| IpAddr::V4(address.ip()))
                .or_else(|| {
                    address
                        .as_sockaddr_in6()
                        .map(|address| IpAddr::V6(address.ip()))
                })
        });
        select_target(bound, ips)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

async fn probe(addr: SocketAddr, budget: Duration) -> Probe {
    let client = match reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(budget)
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            return Probe::Failed {
                reason: error.to_string(),
            };
        }
    };
    match client.get(format!("http://{addr}/health")).send().await {
        Ok(response) => Probe::Answered {
            http_status: response.status().as_u16(),
        },
        Err(error) => Probe::Failed {
            reason: format!("{addr}/health: {error}"),
        },
    }
}

#[derive(Clone, Copy)]
enum Tool {
    Firewall,
    Codesign,
    Alert,
}

async fn diagnostic(tool: Tool, args: &[&str], budget: Duration) -> String {
    pij_core::spawns::record(match tool {
        Tool::Alert => "firewall.startup-alert",
        _ => "firewall.startup-diagnostic",
    });
    let mut command = match tool {
        Tool::Firewall => tokio::process::Command::new(FIREWALL),
        Tool::Codesign => tokio::process::Command::new("/usr/bin/codesign"),
        Tool::Alert => tokio::process::Command::new("/usr/bin/osascript"),
    };
    let program = command
        .as_std()
        .get_program()
        .to_string_lossy()
        .into_owned();
    let output = tokio::time::timeout(budget, command.args(args).kill_on_drop(true).output()).await;
    let text = match output {
        Ok(Ok(output)) => format!(
            "{}: {} {}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        Ok(Err(error)) => error.to_string(),
        Err(_) => "timed out".to_string(),
    };
    format!(
        "{program} {}: {}",
        args.join(" "),
        text.chars().take(2048).collect::<String>().trim()
    )
}

/// Check a bound remote listener and inspect OS metadata without modifying it.
///
/// Linux skips the entire operation, including subprocesses.
pub async fn check(bound: Option<SocketAddr>, executable: &Path) -> Report {
    let mut report = Report {
        bound,
        target: None,
        probe: Probe::Skipped {
            reason: "not macOS".into(),
        },
        diagnostics: Vec::new(),
    };
    if !cfg!(target_os = "macos") {
        return report;
    }
    report.probe = match bound.filter(|addr| !addr.ip().is_loopback()) {
        None => Probe::Skipped {
            reason: "no active non-loopback listener".into(),
        },
        Some(bound) => match target(bound) {
            None => Probe::Failed {
                reason: "no concrete non-loopback address for wildcard listener".into(),
            },
            Some(addr) => {
                report.target = Some(addr);
                probe(addr, PROBE_BUDGET).await
            }
        },
    };
    let exe = executable.to_string_lossy();
    for (tool, args) in [
        (Tool::Firewall, vec!["--getglobalstate"]),
        (Tool::Firewall, vec!["--getstealthmode"]),
        (Tool::Firewall, vec!["--getappblocked", exe.as_ref()]),
        (
            Tool::Codesign,
            vec![
                "--display",
                "--verbose=4",
                "--requirements",
                "-",
                exe.as_ref(),
            ],
        ),
    ] {
        report
            .diagnostics
            .push(diagnostic(tool, &args, TOOL_BUDGET).await);
    }
    report
}

pub(crate) fn start(
    remote: &crate::http::RemoteListener,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let crate::http::RemoteListener::Listening { addr, .. } = remote else {
        return;
    };
    if !cfg!(target_os = "macos") || addr.ip().is_loopback() {
        return;
    }
    let bound = *addr;
    tokio::spawn(async move {
        tokio::select! {
            _ = stop.wait_for(|stopped| *stopped) => {}
            () = async {
                let executable = std::env::current_exe().unwrap_or_default();
                let report = check(Some(bound), &executable).await;
                if report.failed() {
                    eprintln!("ERROR: {}", report.message());
                    let _ = diagnostic(
                        Tool::Alert,
                        &["-e", "on run argv\n display alert \"pij-rs remote listener failed\" message (item 1 of argv) as critical giving up after 15\nend run", &report.message()],
                        Duration::from_secs(20),
                    ).await;
                } else {
                    eprintln!("pij-rs: {}", report.message());
                }
            } => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, http::header::LOCATION, routing::get};

    #[test]
    fn wildcard_uses_non_loopback_and_prefers_tailnet_not_a_false_loopback_pass() {
        let bound = "0.0.0.0:7471".parse().unwrap();
        let candidates = ["127.0.0.1", "192.0.2.1", "100.64.1.2"].map(|ip| ip.parse().unwrap());
        assert_eq!(
            select_target(bound, candidates.into_iter()),
            Some("100.64.1.2:7471".parse().unwrap())
        );
        assert!(select_target(bound, ["127.0.0.1".parse().unwrap()].into_iter()).is_none());
        assert!(
            select_target(
                "[::]:7471".parse().unwrap(),
                ["127.0.0.1", "192.0.2.1", "fe80::1"]
                    .map(|ip| ip.parse().unwrap())
                    .into_iter()
            )
            .is_none()
        );
        assert_eq!(
            select_target("100.64.1.3:7471".parse().unwrap(), std::iter::empty()),
            Some("100.64.1.3:7471".parse().unwrap())
        );
    }

    #[tokio::test]
    async fn any_http_response_is_success_without_following_redirects_but_stalled_http_fails() {
        let budget = pij_testkit::time::scaled(Duration::from_secs(2));
        for status in [200, 401, 302, 503] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(
                    listener,
                    Router::new().route(
                        "/health",
                        get(move || async move {
                            (
                                axum::http::StatusCode::from_u16(status).unwrap(),
                                [(LOCATION, "http://127.0.0.1:1/not-followed")],
                            )
                        }),
                    ),
                )
                .await
                .unwrap();
            });
            let result = probe(addr, budget).await;
            server.abort();
            let _ = server.await;
            assert!(matches!(result, Probe::Answered { http_status } if http_status == status));
        }

        let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let result = probe(
            stalled.local_addr().unwrap(),
            pij_testkit::time::scaled(Duration::from_millis(100)),
        )
        .await;
        assert!(matches!(result, Probe::Failed { .. }));
    }

    #[test]
    fn permitted_diagnostic_cannot_override_a_failed_probe() {
        let report = Report {
            bound: Some("100.64.1.2:7461".parse().unwrap()),
            target: Some("100.64.1.2:7461".parse().unwrap()),
            probe: Probe::Failed {
                reason: "timed out".into(),
            },
            diagnostics: vec!["Incoming connection is permitted.".into()],
        };
        assert!(report.failed());
        let message = report.message();
        assert!(message.contains("FAILED"));
        assert!(message.contains("remove and re-add"));
        assert!(message.contains("MDM"));
    }
}
