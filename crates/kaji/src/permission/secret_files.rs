//! Files that commonly hold credentials. SmartApprove never lets a read of
//! one through without asking, whatever tool or command does the reading.
//! Names are compared without regard to case.

use std::path::{Component, Path};

const SECRET_NAMES: [&str; 4] = [".env", ".netrc", ".npmrc", ".pypirc"];
const SECRET_NAME_PREFIXES: [&str; 6] = [
    ".env.",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "credentials",
    "secrets",
];
const SECRET_EXTENSIONS: [&str; 5] = [".pem", ".key", ".p12", ".pfx", ".kdbx"];
const SECRET_DIRECTORIES: [&str; 4] = [".ssh", ".aws", ".gnupg", ".kube"];
const DOCKER_CONFIG: [&str; 2] = [".docker", "config.json"];

/// Whether `path`, as written, names a credential file or a place inside a
/// credential directory.
pub fn looks_like_a_secret(path: &Path) -> bool {
    let names: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect();
    let Some(file_name) = names.last() else {
        return false;
    };
    SECRET_NAMES.contains(&file_name.as_str())
        || SECRET_NAME_PREFIXES
            .iter()
            .any(|prefix| file_name.starts_with(prefix))
        || SECRET_EXTENSIONS
            .iter()
            .any(|extension| file_name.ends_with(extension))
        || names
            .iter()
            .any(|name| SECRET_DIRECTORIES.contains(&name.as_str()))
        || names.windows(2).any(|pair| pair == DOCKER_CONFIG)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case(".env")]
    #[test_case("app/.ENV")]
    #[test_case(".env.local")]
    #[test_case("certs/server.pem")]
    #[test_case("tls/Server.KEY")]
    #[test_case("store.p12")]
    #[test_case("store.pfx")]
    #[test_case("vault.kdbx")]
    #[test_case("keys/id_rsa.pub")]
    #[test_case("id_ed25519")]
    #[test_case("id_ecdsa")]
    #[test_case("/home/me/.netrc")]
    #[test_case(".npmrc")]
    #[test_case(".pypirc")]
    #[test_case("credentials.json")]
    #[test_case("config/secrets.yaml")]
    #[test_case("/home/me/.ssh/config")]
    #[test_case(".aws/config")]
    #[test_case(".gnupg/pubring.kbx")]
    #[test_case(".kube/config")]
    #[test_case("/home/me/.docker/config.json")]
    fn credential_files_are_recognized(path: &str) {
        assert!(looks_like_a_secret(Path::new(path)), "{path}");
    }

    #[test_case("README.md")]
    #[test_case("app/environment.py")]
    #[test_case(".envrc")]
    #[test_case("docs/keyboard.md")]
    #[test_case("config.json")]
    #[test_case("src/secret_sauce.rs")]
    #[test_case(".")]
    fn ordinary_files_are_not(path: &str) {
        assert!(!looks_like_a_secret(Path::new(path)), "{path}");
    }
}
