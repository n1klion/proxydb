//! Resolution of credential references used in the config.
//!
//! Plain connection strings are intentionally not accepted so that the config
//! file itself never contains credentials.

/// Resolve a secret reference:
/// - `env:NAME` — environment variable of the daemon process;
/// - `file:/path` — file contents (trimmed); keep it `chmod 600`;
/// - `keychain:SERVICE[#ACCOUNT]` — macOS Keychain generic password (account defaults to `proxydb`);
/// - `cmd:COMMAND` — stdout of a shell command (e.g. `op read op://vault/item/uri`).
pub fn resolve(spec: &str) -> Result<String, String> {
    let (scheme, rest) = spec
        .split_once(':')
        .ok_or_else(|| format!("bad secret reference {spec:?}: expected env:, file:, keychain: or cmd:"))?;
    let value = match scheme {
        "env" => std::env::var(rest).map_err(|_| format!("environment variable {rest} is not set"))?,
        "file" => {
            let path = crate::config::expand_tilde(rest);
            std::fs::read_to_string(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?
        }
        "keychain" => keychain(rest)?,
        "cmd" => {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(rest)
                .stderr(std::process::Stdio::inherit())
                .output()
                .map_err(|e| format!("cannot run secret command: {e}"))?;
            if !out.status.success() {
                return Err(format!("secret command failed with {}", out.status));
            }
            String::from_utf8(out.stdout).map_err(|_| "secret command output is not UTF-8".to_string())?
        }
        _ => {
            return Err(format!(
                "unsupported secret scheme {scheme:?} (plain URIs are not allowed in the config): use env:, file:, keychain: or cmd:"
            ));
        }
    };
    let value = value.trim().to_string();
    if value.is_empty() {
        return Err(format!("secret {scheme}:… resolved to an empty value"));
    }
    Ok(value)
}

#[cfg(target_os = "macos")]
fn keychain(spec: &str) -> Result<String, String> {
    let (service, account) = spec.split_once('#').unwrap_or((spec, "proxydb"));
    let bytes = security_framework::passwords::get_generic_password(service, account)
        .map_err(|e| format!("keychain item service={service} account={account}: {e}"))?;
    String::from_utf8(bytes).map_err(|_| "keychain item is not UTF-8".to_string())
}

#[cfg(not(target_os = "macos"))]
fn keychain(_spec: &str) -> Result<String, String> {
    Err("keychain: is only supported on macOS".into())
}

#[cfg(test)]
mod tests {
    use super::resolve;

    #[test]
    fn rejects_plain_uri() {
        assert!(resolve("mongodb://u:p@host").is_err());
    }

    #[test]
    fn env_and_cmd() {
        // SAFETY: test-only, single-threaded access to a unique variable name.
        unsafe { std::env::set_var("PROXYDB_TEST_SECRET", " mongodb://x \n") };
        assert_eq!(resolve("env:PROXYDB_TEST_SECRET").unwrap(), "mongodb://x");
        assert_eq!(resolve("cmd:echo hi").unwrap(), "hi");
        assert!(resolve("env:PROXYDB_DEFINITELY_UNSET").is_err());
    }
}
