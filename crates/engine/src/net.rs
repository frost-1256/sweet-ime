//! Environment for the system curl child process.
//!
//! `--disable`/`-q` only disables `.curlrc`. curl still honors CA bundle,
//! TLS backend and proxy environment variables, so a process that can set
//! them could redirect the updater or a feedback upload to another server.
//! The child gets these removed: it uses the system trust store and no proxy.

use std::process::Command;

/// Removes the curl variables that can change TLS trust or the proxy, and
/// enforces TLS 1.2+ with a bounded connect timeout.
pub fn secure_curl(command: &mut Command) {
    for name in [
        "CURL_CA_BUNDLE",
        "CURL_CA_PATH",
        "CURL_SSL_BACKEND",
        "CURL_HOME",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
        "SSLKEYLOGFILE",
        "OPENSSL_CONF",
        "OPENSSL_MODULES",
        "OPENSSL_ENGINES",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
    ] {
        command.env_remove(name);
    }
    command.args(["--tlsv1.2", "--connect-timeout", "15"]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_ca_and_proxy_environment() {
        let mut command = Command::new("curl");
        secure_curl(&mut command);
        let removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for var in [
            "CURL_CA_BUNDLE",
            "CURL_CA_PATH",
            "HTTPS_PROXY",
            "SSL_CERT_FILE",
            "SSLKEYLOGFILE",
            "OPENSSL_CONF",
        ] {
            assert!(removed.iter().any(|name| name == var), "missing {var}");
        }
        let args: Vec<_> = command.get_args().collect();
        assert!(args.windows(1).any(|w| w[0] == "--tlsv1.2"));
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--connect-timeout" && w[1] == "15")
        );
    }
}
