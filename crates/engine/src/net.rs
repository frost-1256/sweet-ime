//! Environment for the system curl child process.
//!
//! `--disable`/`-q` only disables `.curlrc`. curl still honors CA bundle,
//! TLS backend and proxy environment variables, so a process that can set
//! them could redirect the updater or a feedback upload to another server.
//! The child gets these removed: it uses the system trust store and no proxy.

use std::process::Command;

/// Removes the curl variables that can change TLS trust or the proxy.
pub fn secure_curl(command: &mut Command) {
    for name in [
        "CURL_CA_BUNDLE",
        "CURL_SSL_BACKEND",
        "CURL_HOME",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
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
        assert!(removed.iter().any(|name| name == "CURL_CA_BUNDLE"));
        assert!(removed.iter().any(|name| name == "HTTPS_PROXY"));
        assert!(removed.iter().any(|name| name == "SSL_CERT_FILE"));
    }
}
