//! Outbound traffic limited to named hosts, for the Docker driver. The
//! Kubernetes driver uses the same proxy behind a NetworkPolicy; see
//! [`super::kubernetes`].
//!
//! Two parts do the work:
//!
//! 1. The session's container sits on a Docker network with no route out
//!    (`--internal`). From there it reaches no host on the internet, by name
//!    or by address, and no name outside the network resolves.
//! 2. A proxy (Squid) runs in a second container, on that network and on the
//!    ordinary one. It forwards a request only when the host is on the list.
//!
//! The first part is the lock: a program that ignores the proxy settings
//! reaches nothing. The second is the one door.
//!
//! The proxy checks the host name the client asks for. It does not open TLS
//! traffic, so it sees the name and the byte counts and nothing else. It
//! takes ports 80 and 443 only.

use crate::{Error, Result};

/// The proxy image when the config names none. It needs `sh` and `squid` on
/// the path and must run as root or as a user that can write `/tmp`.
pub const DEFAULT_PROXY_IMAGE: &str = "ubuntu/squid:6.6-24.04_edge";

/// The name the proxy has on the session's network.
pub const PROXY_ALIAS: &str = "egress-proxy";

/// The port the proxy listens on.
pub const PROXY_PORT: u16 = 3128;

/// Where the proxy writes one line per request, inside its container.
pub const ACCESS_LOG: &str = "/tmp/access.log";

/// Where the proxy writes its own messages, inside its container.
pub const PROXY_LOG: &str = "/tmp/cache.log";

/// The line in [`PROXY_LOG`] that says the proxy takes requests.
pub const READY_LINE: &str = "Accepting HTTP Socket connections";

/// Starts the proxy: writes the config it was handed in `SQUID_CONF`, then
/// becomes Squid in the foreground.
///
/// The limit on open files comes first. Squid sets memory aside for every
/// file it may open, and some container runtimes allow a billion: Squid
/// then needs more memory than its container has and is ended before it
/// takes a request.
pub const START_SCRIPT: &str = "ulimit -n 16384 2>/dev/null; printf '%s' \"$SQUID_CONF\" > /tmp/milyan-squid.conf && exec squid -f /tmp/milyan-squid.conf -N";

/// Environment variables that send a program's traffic to the proxy. Both
/// spellings: some programs read only the lower-case one.
pub fn proxy_environment() -> Vec<(&'static str, String)> {
    proxy_environment_at(PROXY_ALIAS)
}

/// The same variables for a proxy at `host`, a name or an address.
pub fn proxy_environment_at(host: &str) -> Vec<(&'static str, String)> {
    let proxy = format!("http://{host}:{PROXY_PORT}");
    let local = "localhost,127.0.0.1,::1".to_string();
    vec![
        ("HTTP_PROXY", proxy.clone()),
        ("HTTPS_PROXY", proxy.clone()),
        ("http_proxy", proxy.clone()),
        ("https_proxy", proxy),
        ("NO_PROXY", local.clone()),
        ("no_proxy", local),
    ]
}

/// Checks one entry of an allow list and returns it in lower case.
///
/// An entry is a host name (`pypi.org`), or a name with `*.` in front for
/// every host under it (`*.pythonhosted.org`; the name itself is not
/// included). No scheme, port, path or space.
pub fn checked_host(entry: &str) -> Result<String> {
    let refuse = |why: &str| {
        Err(Error::Config(format!(
            "egress.allowHosts: {entry:?} {why}; write a host name such as pypi.org or *.pythonhosted.org"
        )))
    };
    let host = entry.to_ascii_lowercase();
    let name = host.strip_prefix("*.").unwrap_or(&host);
    if name.is_empty() {
        return refuse("is not a host name");
    }
    if name.contains('*') {
        return refuse("has a * that is not a leading \"*.\"");
    }
    if name.len() > 253 {
        return refuse("is too long");
    }
    for label in name.split('.') {
        let plain = label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        if label.is_empty() || !plain || label.starts_with('-') || label.ends_with('-') {
            return refuse("is not a host name");
        }
    }
    Ok(host)
}

/// A regular expression that matches exactly the hosts an entry names.
/// The entry must have passed [`checked_host`]: its only character with a
/// meaning in a regular expression is then the dot.
fn host_regex(host: &str) -> String {
    match host.strip_prefix("*.") {
        Some(parent) => format!("^(.+\\.){}$", parent.replace('.', "\\.")),
        None => format!("^{}$", host.replace('.', "\\.")),
    }
}

/// The Squid config that lets `hosts` through and nothing else.
pub fn squid_config(hosts: &[String]) -> String {
    let allowed: Vec<String> = hosts.iter().map(|host| host_regex(host)).collect();
    // `-n`: compare the name as the client wrote it. Without it Squid looks
    // up the name of a bare address, and whoever owns the address chooses
    // that name.
    format!(
        "http_port {PROXY_PORT}\n\
         acl allowed dstdom_regex -n -i {}\n\
         acl web_ports port 80 443\n\
         acl tls_ports port 443\n\
         acl CONNECT method CONNECT\n\
         http_access deny !web_ports\n\
         http_access deny CONNECT !tls_ports\n\
         http_access allow allowed\n\
         http_access deny all\n\
         cache deny all\n\
         access_log stdio:{ACCESS_LOG}\n\
         cache_log {PROXY_LOG}\n\
         pid_filename none\n\
         shutdown_lifetime 1 seconds\n",
        allowed.join(" ")
    )
}

/// The hosts the proxy turned away, from its access log: each once, in the
/// order first seen.
pub fn denied_hosts(access_log: &str) -> Vec<String> {
    let mut denied: Vec<String> = Vec::new();
    for line in access_log.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // time, duration, client, result/status, bytes, method, target, ...
        let [_, _, _, result, _, method, target, ..] = fields.as_slice() else {
            continue;
        };
        if !result.starts_with("TCP_DENIED") {
            continue;
        }
        let host = if *method == "CONNECT" {
            target.rsplit_once(':').map_or(*target, |(host, _)| host)
        } else {
            let rest = target.split_once("://").map_or(*target, |(_, rest)| rest);
            let authority = rest.split('/').next().unwrap_or(rest);
            authority
                .rsplit_once(':')
                .map_or(authority, |(host, _)| host)
        };
        if !denied.iter().any(|seen| seen == host) {
            denied.push(host.to_string());
        }
    }
    denied
}
