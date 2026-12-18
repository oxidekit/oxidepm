//! Daemon-side secret resolution routed to the single enabled `provider.secret` adapter.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use oxidepm_adapter_proto::codes::{self, rpc};
use oxidepm_adapter_proto::messages::{method, ProviderSecretParams};
use oxidepm_core::{Error, Result};

use super::conn::CallError;
use super::host::{AdapterHost, SecretProviderState};
use crate::supervisor::secrets::{SecretSource, SecretValue};

/// Total per-reference deadline including waiting for the provider adapter to become ready.
pub const SECRET_RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(feature = "test-hooks")]
fn test_secret_timeout() -> Option<Duration> {
    std::env::var("OXIDEPM_TEST_SECRET_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
}

#[cfg(not(feature = "test-hooks"))]
fn test_secret_timeout() -> Option<Duration> {
    None
}

/// Resolves secret references through the bound [`AdapterHost`].
pub struct DaemonSecrets {
    host: OnceLock<Arc<AdapterHost>>,
    timeout: Duration,
}

impl Default for DaemonSecrets {
    fn default() -> Self {
        Self {
            host: OnceLock::new(),
            timeout: test_secret_timeout().unwrap_or(SECRET_RESOLVE_TIMEOUT),
        }
    }
}

impl DaemonSecrets {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn bind(&self, host: Arc<AdapterHost>) {
        let _ = self.host.set(host);
    }
}

#[async_trait]
impl SecretSource for DaemonSecrets {
    async fn resolve(&self, app_id: u32, app_name: &str, reference: &str) -> Result<SecretValue> {
        let Some(host) = self.host.get() else {
            return Err(Error::AdapterMissing(format!(
                "app '{app_name}' needs a secrets provider to resolve '{reference}': enable one"
            )));
        };
        let entry = match host.secret_provider() {
            SecretProviderState::Enabled(entry) => entry,
            SecretProviderState::Disabled(name) => {
                return Err(Error::AdapterMissing(format!(
                    "app '{app_name}' needs a secrets provider to resolve '{reference}': adapter '{name}' is installed but not enabled. Run: oxidepm adapter enable {name}"
                )));
            }
            SecretProviderState::Missing => {
                return Err(Error::AdapterMissing(format!(
                    "app '{app_name}' needs a secrets provider to resolve '{reference}': enable one"
                )));
            }
            SecretProviderState::Ambiguous(names) => {
                return Err(Error::AdapterInvalid(format!(
                    "app '{app_name}' cannot resolve '{reference}': multiple secrets providers are enabled ({})",
                    names.join(", ")
                )));
            }
        };

        let provider = entry.name();
        let params = ProviderSecretParams {
            reference: reference.to_string(),
            app_id,
            app_name: app_name.to_string(),
        };
        let (conn, reply) = entry
            .call_raw_within(method::PROVIDER_SECRET, &params, self.timeout)
            .await
            .map_err(|err| map_transport_error(err, provider, app_name, reference))?;

        let mut raw = match reply {
            Ok(raw) => raw,
            Err(CallError::Remote(remote)) => {
                let code_name = remote
                    .data
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(|v| v.as_str())
                    .or_else(|| codes::name_for_rpc_code(remote.code));
                return Err(match code_name {
                    Some(codes::E_SECRET_DENIED) | Some(codes::E_POLICY_DENIED) => {
                        Error::SecretDenied(format!(
                            "secret reference '{reference}' for app '{app_name}' was denied by provider '{provider}'"
                        ))
                    }
                    Some(codes::E_SECRET_UNKNOWN) => Error::SecretUnknown(format!(
                        "secret reference '{reference}' for app '{app_name}' is unknown to provider '{provider}'"
                    )),
                    _ if remote.code == rpc::SECRET_DENIED
                        || remote.code == rpc::PERMISSION_DENIED =>
                    {
                        Error::SecretDenied(format!(
                            "secret reference '{reference}' for app '{app_name}' was denied by provider '{provider}'"
                        ))
                    }
                    _ if remote.code == rpc::SECRET_UNKNOWN => Error::SecretUnknown(format!(
                        "secret reference '{reference}' for app '{app_name}' is unknown to provider '{provider}'"
                    )),
                    _ => Error::AdapterUnavailable(format!(
                        "secret provider '{provider}' refused reference '{reference}' for app '{app_name}'"
                    )),
                });
            }
            Err(CallError::Timeout) => {
                return Err(Error::AdapterTimeout(format!(
                    "secret provider '{provider}' timed out resolving reference '{reference}' for app '{app_name}'"
                )));
            }
            Err(CallError::Crashed(_)) => {
                return Err(Error::AdapterCrashed(format!(
                    "secret provider '{provider}' exited while resolving reference '{reference}' for app '{app_name}'"
                )));
            }
            Err(CallError::Busy) => {
                return Err(Error::AdapterBusy(format!(
                    "secret provider '{provider}' is busy while resolving reference '{reference}' for app '{app_name}'"
                )));
            }
            Err(_) => {
                return Err(Error::AdapterProtocol(format!(
                    "secret provider '{provider}' returned a malformed reply for reference '{reference}' of app '{app_name}'"
                )));
            }
        };

        let value = match raw.remove("value") {
            Some(serde_json::Value::String(value)) => value,
            other => {
                zeroize_json_value(&mut serde_json::Value::Object(raw));
                if let Some(mut v) = other {
                    zeroize_json_value(&mut v);
                }
                conn.strike("a reply of the wrong shape");
                return Err(Error::AdapterProtocol(format!(
                    "secret provider '{provider}' returned an invalid reply shape for reference '{reference}' of app '{app_name}'"
                )));
            }
        };
        zeroize_json_value(&mut serde_json::Value::Object(raw));
        SecretValue::from_provider_reply(value).map_err(|reason| {
            conn.strike("an invalid secret value");
            Error::AdapterProtocol(format!(
                "secret provider '{provider}' returned an invalid value for reference '{reference}' of app '{app_name}': {reason}"
            ))
        })
    }
}

fn zeroize_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            let mut bytes = std::mem::take(s).into_bytes();
            bytes.fill(0);
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                zeroize_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                zeroize_json_value(v);
            }
        }
        _ => {}
    }
}

fn map_transport_error(err: Error, provider: &str, app_name: &str, reference: &str) -> Error {
    match err {
        Error::AdapterTimeout(_) => Error::AdapterTimeout(format!(
            "secret provider '{provider}' timed out resolving reference '{reference}' for app '{app_name}'"
        )),
        Error::AdapterUnavailable(_) => Error::AdapterUnavailable(format!(
            "secret provider '{provider}' is unavailable while resolving reference '{reference}' for app '{app_name}'"
        )),
        Error::AdapterMissing(_) => Error::AdapterMissing(format!(
            "app '{app_name}' needs a secrets provider to resolve '{reference}': enable one"
        )),
        Error::AdapterTampered(_) => Error::AdapterTampered(format!(
            "secret provider '{provider}' failed integrity verification while resolving reference '{reference}' for app '{app_name}'"
        )),
        Error::AdapterBusy(_) => Error::AdapterBusy(format!(
            "secret provider '{provider}' is busy while resolving reference '{reference}' for app '{app_name}'"
        )),
        Error::AdapterCrashed(_) => Error::AdapterCrashed(format!(
            "secret provider '{provider}' exited while resolving reference '{reference}' for app '{app_name}'"
        )),
        _ => Error::AdapterUnavailable(format!(
            "secret provider '{provider}' could not resolve reference '{reference}' for app '{app_name}'"
        )),
    }
}
