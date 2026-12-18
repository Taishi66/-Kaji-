use crate::config::Config;
use crate::providers::api_client::TlsConfig;
use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;

pub const CLIENT_CERT_KEY: &str = "KAJI_CLIENT_CERT_PATH";
pub const CLIENT_KEY_KEY: &str = "KAJI_CLIENT_KEY_PATH";
pub const CA_CERT_KEY: &str = "KAJI_CA_CERT_PATH";

pub fn provider_tls_config_from_config(config: &Config) -> Result<Option<TlsConfig>> {
    let mut tls_config = TlsConfig::new();
    let mut has_tls_config = false;

    if let Some((cert_path, key_path)) = client_identity_from_config(config)? {
        tls_config = tls_config.with_client_cert_and_key(cert_path, key_path);
        has_tls_config = true;
    }

    if let Ok(ca_cert_path) = config.get_param::<String>(CA_CERT_KEY) {
        tls_config = tls_config.with_ca_cert(readable_path(CA_CERT_KEY, ca_cert_path)?);
        has_tls_config = true;
    }

    Ok(has_tls_config.then_some(tls_config))
}

/// The client certificate and key paths, both set and readable, or neither.
pub fn client_identity_from_config(config: &Config) -> Result<Option<(PathBuf, PathBuf)>> {
    let client_cert_path = config.get_param::<String>(CLIENT_CERT_KEY).ok();
    let client_key_path = config.get_param::<String>(CLIENT_KEY_KEY).ok();

    match (client_cert_path, client_key_path) {
        (Some(cert_path), Some(key_path)) => Ok(Some((
            readable_path(CLIENT_CERT_KEY, cert_path)?,
            readable_path(CLIENT_KEY_KEY, key_path)?,
        ))),
        (Some(_), None) => bail!(
            "Client certificate provided ({CLIENT_CERT_KEY}) but no private key ({CLIENT_KEY_KEY})"
        ),
        (None, Some(_)) => bail!(
            "Client private key provided ({CLIENT_KEY_KEY}) but no certificate ({CLIENT_CERT_KEY})"
        ),
        (None, None) => Ok(None),
    }
}

fn readable_path(setting: &str, value: String) -> Result<PathBuf> {
    let path = PathBuf::from(value);
    std::fs::read(&path).map_err(|error| {
        anyhow!(
            "{setting} is set to {} but the file cannot be read: {error}",
            path.display()
        )
    })?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn config_with(values: &[(&str, String)]) -> (Config, NamedTempFile, NamedTempFile) {
        let config_file = NamedTempFile::new().unwrap();
        let secrets_file = NamedTempFile::new().unwrap();
        let config =
            Config::new_with_file_secrets(config_file.path(), secrets_file.path()).unwrap();
        for (key, value) in values {
            config.set_param(key, value).unwrap();
        }
        (config, config_file, secrets_file)
    }

    fn unset_tls_environment() -> env_lock::EnvGuard<'static> {
        env_lock::lock_env([
            ("KAJI_CA_CERT_PATH", None::<&str>),
            ("KAJI_CLIENT_CERT_PATH", None::<&str>),
            ("KAJI_CLIENT_KEY_PATH", None::<&str>),
        ])
    }

    #[test]
    fn missing_ca_certificate_is_an_error_naming_setting_and_path() {
        let _guard = unset_tls_environment();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-ca.pem");
        let (config, _config_file, _secrets_file) =
            config_with(&[("KAJI_CA_CERT_PATH", missing.to_string_lossy().to_string())]);

        let message = format!(
            "{:#}",
            provider_tls_config_from_config(&config).unwrap_err()
        );

        assert!(message.contains("KAJI_CA_CERT_PATH"), "{message}");
        assert!(
            message.contains(&missing.display().to_string()),
            "{message}"
        );
    }

    #[test]
    fn readable_ca_certificate_is_accepted() {
        let _guard = unset_tls_environment();
        let ca_file = NamedTempFile::new().unwrap();
        let (config, _config_file, _secrets_file) = config_with(&[(
            "KAJI_CA_CERT_PATH",
            ca_file.path().to_string_lossy().to_string(),
        )]);

        let tls_config = provider_tls_config_from_config(&config)
            .unwrap()
            .expect("CA certificate should produce a TLS config");

        assert_eq!(tls_config.ca_cert_path.as_deref(), Some(ca_file.path()));
    }

    #[test]
    fn a_directory_is_not_a_readable_certificate() {
        let _guard = unset_tls_environment();
        let dir = tempfile::tempdir().unwrap();
        let (config, _config_file, _secrets_file) = config_with(&[(
            "KAJI_CA_CERT_PATH",
            dir.path().to_string_lossy().to_string(),
        )]);

        let message = format!(
            "{:#}",
            provider_tls_config_from_config(&config).unwrap_err()
        );

        assert!(message.contains("KAJI_CA_CERT_PATH"), "{message}");
    }

    #[test]
    fn a_client_certificate_without_key_is_an_error() {
        let _guard = unset_tls_environment();
        let cert_file = NamedTempFile::new().unwrap();
        let (config, _config_file, _secrets_file) = config_with(&[(
            "KAJI_CLIENT_CERT_PATH",
            cert_file.path().to_string_lossy().to_string(),
        )]);

        let message = format!("{:#}", client_identity_from_config(&config).unwrap_err());

        assert!(message.contains("KAJI_CLIENT_KEY_PATH"), "{message}");
        assert!(provider_tls_config_from_config(&config).is_err());
    }

    #[test]
    fn an_unreadable_client_key_names_setting_and_path() {
        let _guard = unset_tls_environment();
        let cert_file = NamedTempFile::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-key.pem");
        let (config, _config_file, _secrets_file) = config_with(&[
            (
                "KAJI_CLIENT_CERT_PATH",
                cert_file.path().to_string_lossy().to_string(),
            ),
            (
                "KAJI_CLIENT_KEY_PATH",
                missing.to_string_lossy().to_string(),
            ),
        ]);

        let message = format!("{:#}", client_identity_from_config(&config).unwrap_err());

        assert!(message.contains("KAJI_CLIENT_KEY_PATH"), "{message}");
        assert!(
            message.contains(&missing.display().to_string()),
            "{message}"
        );
    }
}
