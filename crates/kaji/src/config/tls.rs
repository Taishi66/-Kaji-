use crate::config::Config;
use crate::providers::api_client::TlsConfig;
use anyhow::{anyhow, bail, Result};
use std::path::PathBuf;

pub fn provider_tls_config_from_config(config: &Config) -> Result<Option<TlsConfig>> {
    let mut tls_config = TlsConfig::new();
    let mut has_tls_config = false;

    let client_cert_path = config.get_param::<String>("KAJI_CLIENT_CERT_PATH").ok();
    let client_key_path = config.get_param::<String>("KAJI_CLIENT_KEY_PATH").ok();

    match (client_cert_path, client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            tls_config = tls_config.with_client_cert_and_key(
                readable_path("KAJI_CLIENT_CERT_PATH", cert_path)?,
                readable_path("KAJI_CLIENT_KEY_PATH", key_path)?,
            );
            has_tls_config = true;
        }
        (Some(_), None) => {
            bail!(
                "Client certificate provided (KAJI_CLIENT_CERT_PATH) but no private key (KAJI_CLIENT_KEY_PATH)"
            );
        }
        (None, Some(_)) => {
            bail!(
                "Client private key provided (KAJI_CLIENT_KEY_PATH) but no certificate (KAJI_CLIENT_CERT_PATH)"
            );
        }
        (None, None) => {}
    }

    if let Ok(ca_cert_path) = config.get_param::<String>("KAJI_CA_CERT_PATH") {
        tls_config = tls_config.with_ca_cert(readable_path("KAJI_CA_CERT_PATH", ca_cert_path)?);
        has_tls_config = true;
    }

    Ok(has_tls_config.then_some(tls_config))
}

fn readable_path(setting: &str, value: String) -> Result<PathBuf> {
    let path = PathBuf::from(value);
    std::fs::File::open(&path).map_err(|error| {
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
}
