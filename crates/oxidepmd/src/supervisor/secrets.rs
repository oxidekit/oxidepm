//! In-memory secret values, launch-scoped retention registry, and provider source trait.
//!
//! Secret values never enter `AppSpec`, database rows, `saved.json`, snapshots, audit logs,
//! or error messages. Owned buffers are overwritten with zeros when dropped.

use async_trait::async_trait;
use oxidepm_adapter_proto::messages::{MAX_SECRET_VALUE_BYTES, MIN_SECRET_VALUE_BYTES};
use oxidepm_core::{Error, Result};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{compiler_fence, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::handle::AppId;

/// How long resolved secret values stay registered for scrubbing after a child exits.
pub const SECRET_GRACE: Duration = Duration::from_secs(60);

/// A single validated secret value held in owned memory and overwritten with zeros on drop.
pub struct SecretValue(Vec<u8>);

impl SecretValue {
    /// Validate a provider reply: valid UTF-8 (already enforced by `String`), no NUL bytes,
    /// and length in `MIN_SECRET_VALUE_BYTES..=MAX_SECRET_VALUE_BYTES` (6 to 8192 bytes).
    pub fn from_provider_reply(value: String) -> std::result::Result<Self, &'static str> {
        let bytes = value.into_bytes();
        if bytes.len() < MIN_SECRET_VALUE_BYTES {
            let mut bytes = bytes;
            bytes.fill(0);
            compiler_fence(Ordering::SeqCst);
            return Err("secret value is shorter than the 6-byte minimum");
        }
        if bytes.len() > MAX_SECRET_VALUE_BYTES {
            let mut bytes = bytes;
            bytes.fill(0);
            compiler_fence(Ordering::SeqCst);
            return Err("secret value exceeds the 8192-byte limit");
        }
        if bytes.contains(&0) {
            let mut bytes = bytes;
            bytes.fill(0);
            compiler_fence(Ordering::SeqCst);
            return Err("secret value contains a NUL byte");
        }
        Ok(Self(bytes))
    }

    /// Construct a secret value directly in tests (including short values for token-scrubbing
    /// tests). Production resolution always goes through [`Self::from_provider_reply`].
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn from_raw_for_test(value: impl Into<String>) -> Self {
        Self(value.into().into_bytes())
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("SecretValue holds valid UTF-8")
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Clone for SecretValue {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Drop for SecretValue {
    fn drop(&mut self) {
        self.0.fill(0);
        compiler_fence(Ordering::SeqCst);
    }
}

impl std::fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// One resolved environment variable binding for a child spawn.
pub struct ResolvedSecret {
    pub key: String,
    pub value: SecretValue,
}

impl std::fmt::Debug for ResolvedSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedSecret")
            .field("key", &self.key)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Immutable bundle of secret values resolved for one launch, shared with capture and live logs.
pub struct SecretValues(Vec<SecretValue>);

impl SecretValues {
    pub fn new(values: Vec<SecretValue>) -> Arc<Self> {
        Arc::new(Self(values))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &SecretValue> {
        self.0.iter()
    }

    /// Owned copies of the raw bytes for constructing a `CaptureScrubber`.
    pub fn to_owned_bytes(&self) -> Vec<Vec<u8>> {
        self.0.iter().map(|v| v.as_bytes().to_vec()).collect()
    }
}

impl std::fmt::Debug for SecretValues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretValues")
            .field("count", &self.0.len())
            .field("values", &"<redacted>")
            .finish()
    }
}

struct LaunchSecrets {
    launch_id: u64,
    values: Arc<SecretValues>,
    expires_at: Option<Instant>,
}

/// Clock source for [`SecretRegistry`] grace expiry (injectable in tests).
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// In-memory registry of active and recently-exited launch secrets, keyed by app id.
///
/// Entries live while the child runs plus [`SECRET_GRACE`] after exit, and are cleared
/// immediately on stop, delete, failed spawn, or daemon shutdown.
pub struct SecretRegistry {
    entries: Mutex<HashMap<AppId, Vec<LaunchSecrets>>>,
    clock: Clock,
    grace: Duration,
}

impl std::fmt::Debug for SecretRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.entries.lock().len();
        f.debug_struct("SecretRegistry")
            .field("apps", &count)
            .field("values", &"<redacted>")
            .finish()
    }
}

impl Default for SecretRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretRegistry {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(Instant::now), SECRET_GRACE)
    }

    pub fn with_clock(clock: Clock, grace: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            clock,
            grace,
        }
    }

    fn prune_locked(entries: &mut HashMap<AppId, Vec<LaunchSecrets>>, now: Instant) {
        entries.retain(|_, list| {
            list.retain(|entry| entry.expires_at.is_none_or(|until| now < until));
            !list.is_empty()
        });
    }

    /// Register resolved values before spawning a child for `(app_id, launch_id)`.
    pub fn register(&self, app_id: AppId, launch_id: u64, values: Arc<SecretValues>) {
        if values.is_empty() {
            return;
        }
        let now = (self.clock)();
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now);
        let list = entries.entry(app_id).or_default();
        list.retain(|e| e.launch_id != launch_id);
        list.push(LaunchSecrets {
            launch_id,
            values,
            expires_at: None,
        });
    }

    /// Mark a child as exited: keep its values for the grace period so draining capture and
    /// tail reads continue to scrub them, then drop and zero them.
    pub fn mark_exited(&self, app_id: AppId, launch_id: u64) {
        let now = (self.clock)();
        let until = now + self.grace;
        let mut entries = self.entries.lock();
        if let Some(list) = entries.get_mut(&app_id) {
            for entry in list.iter_mut() {
                if entry.launch_id == launch_id && entry.expires_at.is_none() {
                    entry.expires_at = Some(until);
                }
            }
        }
        Self::prune_locked(&mut entries, now);
    }

    /// Immediately remove a single launch (used when spawn fails after lookup).
    pub fn remove_launch(&self, app_id: AppId, launch_id: u64) {
        let mut entries = self.entries.lock();
        if let Some(list) = entries.get_mut(&app_id) {
            list.retain(|e| e.launch_id != launch_id);
            if list.is_empty() {
                entries.remove(&app_id);
            }
        }
    }

    /// Immediately remove all entries for an app (stop, delete, or discard).
    pub fn clear_app(&self, app_id: AppId) {
        self.entries.lock().remove(&app_id);
    }

    /// Immediately remove all entries across every app (daemon shutdown).
    pub fn clear_all(&self) {
        self.entries.lock().clear();
    }

    /// Return all active and in-grace secret value bundles for `app_id`, pruning expired ones.
    pub fn values_for(&self, app_id: AppId) -> Vec<Arc<SecretValues>> {
        let now = (self.clock)();
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now);
        entries
            .get(&app_id)
            .map(|list| list.iter().map(|e| Arc::clone(&e.values)).collect())
            .unwrap_or_default()
    }

    /// True if `app_id` currently has any live or in-grace registered secret entries.
    pub fn has_entries(&self, app_id: AppId) -> bool {
        let now = (self.clock)();
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now);
        entries.contains_key(&app_id)
    }

    /// True if no apps have any live or in-grace registered secret entries.
    pub fn is_empty(&self) -> bool {
        let now = (self.clock)();
        let mut entries = self.entries.lock();
        Self::prune_locked(&mut entries, now);
        entries.is_empty()
    }
}

/// Where the supervisor resolves spawn-time secret references (real impl calls the enabled
/// `provider.secret` adapter; tests can inject a stub).
#[async_trait]
pub trait SecretSource: Send + Sync {
    async fn resolve(&self, app_id: u32, app_name: &str, reference: &str) -> Result<SecretValue>;
}

pub type SecretSourceRef = Arc<dyn SecretSource>;

/// Default source when no adapter host is attached.
pub struct NullSecretSource;

#[async_trait]
impl SecretSource for NullSecretSource {
    async fn resolve(&self, _app_id: u32, app_name: &str, reference: &str) -> Result<SecretValue> {
        Err(Error::AdapterMissing(format!(
            "app '{app_name}' needs a secrets provider to resolve '{reference}': enable one"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn secret_types_print_redacted_in_debug() {
        let secret = SecretValue::from_provider_reply("super-secret-marker-987".into()).unwrap();
        let resolved = ResolvedSecret {
            key: "DB_PASS".into(),
            value: secret.clone(),
        };
        let bundle = SecretValues::new(vec![secret.clone()]);
        let registry = SecretRegistry::new();
        registry.register(7, 1, Arc::clone(&bundle));

        for text in [
            format!("{secret:?}"),
            format!("{resolved:?}"),
            format!("{bundle:?}"),
            format!("{registry:?}"),
        ] {
            assert!(!text.contains("super-secret-marker-987"), "{text}");
            assert!(text.contains("<redacted>"), "{text}");
        }
    }

    #[test]
    fn provider_reply_enforces_length_bounds_and_no_nul() {
        assert!(SecretValue::from_provider_reply("12345".into()).is_err());
        assert!(SecretValue::from_provider_reply("123456".into()).is_ok());
        assert!(SecretValue::from_provider_reply("a".repeat(MAX_SECRET_VALUE_BYTES)).is_ok());
        assert!(SecretValue::from_provider_reply("a".repeat(MAX_SECRET_VALUE_BYTES + 1)).is_err());
        assert!(SecretValue::from_provider_reply("abc\0def".into()).is_err());
    }

    #[test]
    fn the_registry_wipes_values_after_the_child_ends_plus_grace() {
        let base = Instant::now();
        let offset_secs = Arc::new(AtomicU64::new(0));
        let clock_offset = Arc::clone(&offset_secs);
        let clock: Clock =
            Arc::new(move || base + Duration::from_secs(clock_offset.load(Ordering::SeqCst)));

        let registry = SecretRegistry::with_clock(clock, Duration::from_secs(60));
        let value = SecretValue::from_provider_reply("secret-marker-clock".into()).unwrap();
        registry.register(42, 1, SecretValues::new(vec![value]));
        assert!(registry.has_entries(42));

        // While live, advancing time does not expire the entry.
        offset_secs.store(300, Ordering::SeqCst);
        assert!(registry.has_entries(42));
        assert_eq!(registry.values_for(42).len(), 1);

        // Once exited, the entry remains for 60 seconds of grace, then disappears.
        registry.mark_exited(42, 1);
        offset_secs.store(359, Ordering::SeqCst);
        assert!(registry.has_entries(42));
        assert_eq!(registry.values_for(42).len(), 1);

        offset_secs.store(360, Ordering::SeqCst);
        assert!(!registry.has_entries(42));
        assert!(registry.values_for(42).is_empty());
        assert!(registry.is_empty());
    }

    #[test]
    fn clear_app_and_clear_all_remove_entries_immediately() {
        let registry = SecretRegistry::new();
        let v1 = SecretValue::from_provider_reply("secret-value-one".into()).unwrap();
        let v2 = SecretValue::from_provider_reply("secret-value-two".into()).unwrap();
        registry.register(1, 1, SecretValues::new(vec![v1]));
        registry.register(2, 1, SecretValues::new(vec![v2]));

        registry.clear_app(1);
        assert!(!registry.has_entries(1));
        assert!(registry.has_entries(2));

        registry.clear_all();
        assert!(registry.is_empty());
    }
}
