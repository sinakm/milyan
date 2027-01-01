//! Egress limited to named hosts: what an allow list may hold, the proxy
//! config it becomes, and how the proxy's log is read. The real proxy is
//! tested in `docker_sandbox.rs`.

use milyan::Error;
use milyan::guardrails::policy::{Egress, Policy};
use milyan::sandbox::egress::{checked_host, denied_hosts, proxy_environment, squid_config};

const DEVELOPMENT: &str = include_str!("../policies/development.yaml");

fn policy_with(hosts: &str) -> milyan::Result<Policy> {
    let any = "allowHosts: [\"*\"]";
    assert!(DEVELOPMENT.contains(any));
    Policy::from_yaml(&DEVELOPMENT.replace(any, &format!("allowHosts: {hosts}")))
}

#[test]
fn an_entry_is_a_host_name_with_an_optional_wildcard_in_front() {
    for (entry, kept) in [
        ("pypi.org", "pypi.org"),
        ("PyPI.org", "pypi.org"),
        ("*.pythonhosted.org", "*.pythonhosted.org"),
        ("files.pythonhosted.org", "files.pythonhosted.org"),
        ("localhost", "localhost"),
        ("xn--bcher-kva.example", "xn--bcher-kva.example"),
        ("10.0.0.7", "10.0.0.7"),
    ] {
        assert_eq!(checked_host(entry).as_deref(), Ok(kept), "{entry}");
    }
    for entry in [
        "",
        "*",
        "*.",
        "https://pypi.org",
        "pypi.org:443",
        "pypi.org/simple",
        "pypi .org",
        "py*.org",
        "*.*.org",
        "a.*.org",
        ".pypi.org",
        "pypi..org",
        "pypi.org.",
        "-pypi.org",
        "pypi-.org",
        "pypi.org|evil.test",
        "(.+)",
        "pypi.org\nhttp_access allow all",
        "bücher.example",
    ] {
        assert!(
            matches!(checked_host(entry), Err(Error::Config(_))),
            "{entry:?} was accepted"
        );
    }
}

#[test]
fn a_policy_names_no_host_any_host_or_checked_hosts() {
    assert_eq!(policy_with("[]").expect("parses").egress(), Egress::None);
    assert_eq!(
        policy_with("[\"*\"]").expect("parses").egress(),
        Egress::Any
    );
    assert_eq!(
        policy_with("[PyPI.org, \"*.pythonhosted.org\"]")
            .expect("parses")
            .egress(),
        Egress::Listed(vec!["pypi.org".into(), "*.pythonhosted.org".into()])
    );

    assert_eq!(
        policy_with("[pypi.org, \"*\"]").err(),
        Some(Error::Config(
            "policy: egress.allowHosts: \"*\" means any host and stands alone".into()
        ))
    );
    assert_eq!(
        policy_with("[\"https://pypi.org\"]").err(),
        Some(Error::Config(
            "policy: egress.allowHosts: \"https://pypi.org\" is not a host name; \
             write a host name such as pypi.org or *.pythonhosted.org"
                .into()
        ))
    );
}

#[test]
fn the_proxy_config_allows_the_listed_hosts_and_denies_the_rest() {
    let config = squid_config(&["pypi.org".into(), "*.pythonhosted.org".into()]);
    assert_eq!(
        config,
        "http_port 3128\n\
         acl allowed dstdom_regex -n -i ^pypi\\.org$ ^(.+\\.)pythonhosted\\.org$\n\
         acl web_ports port 80 443\n\
         acl tls_ports port 443\n\
         acl CONNECT method CONNECT\n\
         http_access deny !web_ports\n\
         http_access deny CONNECT !tls_ports\n\
         http_access allow allowed\n\
         http_access deny all\n\
         cache deny all\n\
         access_log stdio:/tmp/access.log\n\
         cache_log /tmp/cache.log\n\
         pid_filename none\n\
         shutdown_lifetime 1 seconds\n"
    );
    // The denials come before the one allowance, and "deny all" is last.
    let rules: Vec<&str> = config
        .lines()
        .filter(|line| line.starts_with("http_access"))
        .collect();
    assert_eq!(
        rules.iter().filter(|rule| rule.contains("allow")).count(),
        1
    );
    assert_eq!(rules.last(), Some(&"http_access deny all"));
}

#[test]
fn programs_are_pointed_at_the_proxy_in_both_spellings() {
    let environment = proxy_environment();
    let value = |name: &str| {
        environment
            .iter()
            .find(|(variable, _)| *variable == name)
            .map(|(_, value)| value.as_str())
    };
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        assert_eq!(value(name), Some("http://egress-proxy:3128"), "{name}");
    }
    assert_eq!(value("NO_PROXY"), value("no_proxy"));
    assert_eq!(value("NO_PROXY"), Some("localhost,127.0.0.1,::1"));
}

#[test]
fn denied_hosts_are_read_from_the_proxy_log_each_once() {
    let log = "\
1798669868.039    141 172.31.0.2 TCP_TUNNEL/200 4538 CONNECT example.com:443 - HIER_DIRECT/172.66.147.243 -
1798669868.701      0 172.31.0.2 TCP_DENIED/403 3392 CONNECT github.com:443 - HIER_NONE/- text/html
1798669868.759      0 172.31.0.2 TCP_DENIED/403 3392 GET http://neverssl.com/ - HIER_NONE/- text/html
1798669868.800      0 172.31.0.2 TCP_DENIED/403 3392 GET http://neverssl.com:8080/a/b?c=d - HIER_NONE/- text/html
1798669868.835     48 172.31.0.2 TCP_MISS/200 1016 GET http://example.com/ - HIER_DIRECT/172.66.147.243 text/html
1798669868.864      0 172.31.0.2 TCP_DENIED/403 3386 CONNECT 1.1.1.1:443 - HIER_NONE/- text/html
1798669868.900      0 172.31.0.2 TCP_DENIED/403 3392 CONNECT github.com:443 - HIER_NONE/- text/html
a broken line
";
    assert_eq!(denied_hosts(log), ["github.com", "neverssl.com", "1.1.1.1"]);
    assert!(denied_hosts("").is_empty());
}
