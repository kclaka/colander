use colander_cache::fifo::FifoCache;
use colander_cache::lru::LruCache;
use colander_cache::sharded::ShardedCache;
use colander_cache::sieve::SieveCache;
use colander_cache::traits::{CacheStats, CachedResponse};

use bytes::Bytes;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

fn raw_key(key: &[u8]) -> String {
    use std::fmt::Write;
    let mut encoded = String::from("\0resp:");
    for byte in key {
        write!(encoded, "{byte:02x}").expect("writing to String cannot fail");
    }
    encoded
}

/// Runtime mode for the dual-cache system.
/// - Demo: updates both caches, serves from primary (fair hit-rate comparison)
/// - Bench: updates only primary cache (true latency/throughput)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheMode {
    Demo,
    Bench,
}

/// Type-erased cache that wraps a ShardedCache with any policy.
enum CacheInner {
    Sieve(ShardedCache<SieveCache>),
    Lru(ShardedCache<LruCache>),
    Fifo(ShardedCache<FifoCache>),
}

impl CacheInner {
    fn insert_if_absent(&self, key: &str, value: &CachedResponse) {
        match self {
            CacheInner::Sieve(c) => c.insert_if_absent(key, value),
            CacheInner::Lru(c) => c.insert_if_absent(key, value),
            CacheInner::Fifo(c) => c.insert_if_absent(key, value),
        }
    }

    fn get(&self, key: &str) -> Option<Arc<CachedResponse>> {
        match self {
            CacheInner::Sieve(c) => c.get(key),
            CacheInner::Lru(c) => c.get(key),
            CacheInner::Fifo(c) => c.get(key),
        }
    }

    fn insert(&self, key: String, value: CachedResponse) {
        match self {
            CacheInner::Sieve(c) => c.insert(key, value),
            CacheInner::Lru(c) => c.insert(key, value),
            CacheInner::Fifo(c) => c.insert(key, value),
        }
    }

    fn remove(&self, key: &str) -> bool {
        match self {
            CacheInner::Sieve(c) => c.remove(key),
            CacheInner::Lru(c) => c.remove(key),
            CacheInner::Fifo(c) => c.remove(key),
        }
    }

    fn remove_live(&self, key: &str) -> bool {
        match self {
            CacheInner::Sieve(c) => c.remove_live(key),
            CacheInner::Lru(c) => c.remove_live(key),
            CacheInner::Fifo(c) => c.remove_live(key),
        }
    }

    fn remaining_ttl(&self, key: &str) -> Option<Duration> {
        match self {
            CacheInner::Sieve(c) => c.remaining_ttl(key),
            CacheInner::Lru(c) => c.remaining_ttl(key),
            CacheInner::Fifo(c) => c.remaining_ttl(key),
        }
    }

    fn stats(&self) -> CacheStats {
        match self {
            CacheInner::Sieve(c) => c.stats(),
            CacheInner::Lru(c) => c.stats(),
            CacheInner::Fifo(c) => c.stats(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            CacheInner::Sieve(c) => c.name(),
            CacheInner::Lru(c) => c.name(),
            CacheInner::Fifo(c) => c.name(),
        }
    }
}

fn build_cache(policy: &str, capacity: usize) -> CacheInner {
    match policy {
        "sieve" => CacheInner::Sieve(ShardedCache::new(capacity, SieveCache::new)),
        "lru" => CacheInner::Lru(ShardedCache::new(capacity, LruCache::new)),
        "fifo" => CacheInner::Fifo(ShardedCache::new(capacity, FifoCache::new)),
        other => panic!("unknown eviction policy: {other}"),
    }
}

/// Dual-cache layer for the proxy.
///
/// Primary cache serves responses. Comparison cache (optional) runs in shadow
/// mode for metrics only. Toggle between demo and bench mode at runtime.
pub struct CacheLayer {
    primary: CacheInner,
    comparison: Option<CacheInner>,
    demo_mode: Arc<AtomicBool>,
    default_ttl_secs: AtomicU64,
    pub max_body_size: usize,
    fill_hasher: RandomState,
    pending_fills: [FillShard; 64],
}

impl CacheLayer {
    pub fn new(
        primary_policy: &str,
        comparison_policy: Option<&str>,
        capacity: usize,
        default_ttl: Duration,
        max_body_size: usize,
    ) -> Self {
        let primary = build_cache(primary_policy, capacity);
        let comparison = comparison_policy.map(|p| build_cache(p, capacity));

        tracing::info!(
            primary = primary.name(),
            comparison = comparison.as_ref().map(|c| c.name()),
            capacity,
            "cache layer initialized"
        );

        Self {
            primary,
            comparison,
            demo_mode: Arc::new(AtomicBool::new(true)),
            default_ttl_secs: AtomicU64::new(default_ttl.as_secs()),
            max_body_size,
            fill_hasher: RandomState::new(),
            pending_fills: std::array::from_fn(|_| Mutex::default()),
        }
    }

    /// Current default TTL (read atomically for hot-reload support).
    pub fn default_ttl(&self) -> Duration {
        Duration::from_secs(self.default_ttl_secs.load(Ordering::Relaxed))
    }

    /// Update the default TTL atomically (no cache data loss).
    pub fn set_default_ttl(&self, secs: u64) {
        self.default_ttl_secs.store(secs, Ordering::Relaxed);
    }

    /// Look up a key in the primary cache. In demo mode, also checks the
    /// comparison cache (for metrics only — result is discarded).
    pub fn get(&self, key: &str) -> CacheLookup {
        let primary_result = self.primary.get(key);

        let comparison_hit = if self.is_demo_mode() {
            if let Some(comp) = &self.comparison {
                let hit = comp.get(key).is_some();
                // A shadow miss still needs the object when primary serves a hit.
                if !hit {
                    if let Some(value) = &primary_result {
                        comp.insert_if_absent(key, value);
                    }
                }
                hit
            } else {
                false
            }
        } else {
            false
        };

        CacheLookup {
            value: primary_result,
            comparison_hit,
        }
    }

    /// Insert into primary cache. In demo mode, also inserts into comparison.
    pub fn insert(&self, key: String, value: CachedResponse) {
        if self.is_demo_mode() {
            if let Some(comp) = &self.comparison {
                comp.insert_if_absent(&key, &value);
            }
        }
        self.primary.insert(key, value);
    }

    /// RESP keys are binary-safe and isolated from HTTP cache keys.
    pub fn get_raw(&self, key: &[u8]) -> Option<Arc<CachedResponse>> {
        self.primary.get(&raw_key(key))
    }

    pub fn remove_raw(&self, key: &[u8]) -> bool {
        self.primary.remove_live(&raw_key(key))
    }

    /// SET without an expiration is persistent until eviction or deletion.
    pub fn insert_raw(&self, key: &[u8], value: Bytes, ttl: Option<Duration>) {
        let response = CachedResponse {
            status: 0,
            headers: vec![],
            body: value,
            inserted_at: Instant::now(),
            ttl: ttl.unwrap_or(Duration::MAX),
        };
        self.primary.insert(raw_key(key), response);
    }

    pub fn raw_ttl(&self, key: &[u8]) -> Option<Duration> {
        self.primary.remaining_ttl(&raw_key(key))
    }

    #[cfg(test)]
    pub fn build_response(
        &self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
        ttl: Option<Duration>,
    ) -> CachedResponse {
        CachedResponse {
            status,
            headers,
            body,
            inserted_at: Instant::now(),
            ttl: ttl.unwrap_or(self.default_ttl()),
        }
    }

    fn fill_shard(&self, key: &str) -> &FillShard {
        let index = self.fill_hasher.hash_one(key) as usize % self.pending_fills.len();
        &self.pending_fills[index]
    }

    pub async fn lookup_http<'a>(&'a self, key: &'a str) -> HttpLookup<'a> {
        let shard = self.fill_shard(key);
        let mut coalesce = true;
        loop {
            let mut completion = {
                let mut fills = shard.lock();
                if let Some(entry) = fills
                    .get_mut(key)
                    .filter(|entry| coalesce && entry.leader_active)
                {
                    // Subscribe under the lock so completion cannot race registration.
                    entry
                        .waiters
                        .get_or_insert_with(|| broadcast::Sender::new(1))
                        .subscribe()
                } else {
                    if let Some(value) = self.get(key).value {
                        return HttpLookup::Hit(value);
                    }
                    let entry = fills.entry(key.to_owned()).or_default();
                    entry.count += 1;
                    if coalesce {
                        entry.leader_active = true;
                    }
                    return HttpLookup::Miss(PendingHttpFill {
                        cache: self,
                        key,
                        shard,
                        generation: entry.generation,
                        notify_waiters: coalesce.then_some(AfterFill::CheckCache),
                    });
                }
            };
            // A stored fill, a canceled leader, or an invalidation triggers a fresh lookup.
            coalesce = !matches!(completion.recv().await, Ok(AfterFill::FetchIndependently));
        }
    }

    /// Invalidate both policy copies and any earlier fills for this key.
    pub fn invalidate_http(&self, key: &str) {
        let mut fills = self.fill_shard(key).lock();
        if let Some(entry) = fills.get_mut(key) {
            entry.advance_generation();
        }
        self.primary.remove(key);
        if let Some(comparison) = &self.comparison {
            comparison.remove(key);
        }
    }

    pub fn primary_stats(&self) -> CacheStats {
        self.primary.stats()
    }

    pub fn comparison_stats(&self) -> Option<CacheStats> {
        self.comparison.as_ref().map(|c| c.stats())
    }

    pub fn primary_name(&self) -> &'static str {
        self.primary.name()
    }

    pub fn comparison_name(&self) -> Option<&'static str> {
        self.comparison.as_ref().map(|c| c.name())
    }

    /// Keep mode updates visible to requests holding either cache during a reload.
    pub fn share_mode_with(&mut self, current: &Self) {
        self.demo_mode = Arc::clone(&current.demo_mode);
    }

    pub fn is_demo_mode(&self) -> bool {
        self.demo_mode.load(Ordering::Relaxed)
    }

    pub fn set_mode(&self, mode: CacheMode) {
        self.demo_mode
            .store(mode == CacheMode::Demo, Ordering::Relaxed);
        tracing::info!(?mode, "cache mode changed");
    }

    pub fn mode(&self) -> CacheMode {
        if self.is_demo_mode() {
            CacheMode::Demo
        } else {
            CacheMode::Bench
        }
    }
}

type FillShard = Mutex<HashMap<String, ActiveFills>>;

#[derive(Default)]
struct ActiveFills {
    count: usize,
    generation: u64,
    leader_active: bool,
    waiters: Option<broadcast::Sender<AfterFill>>,
}

impl ActiveFills {
    fn wake_waiters(&mut self, action: AfterFill) {
        self.leader_active = false;
        if let Some(waiters) = self.waiters.take() {
            let _ = waiters.send(action);
        }
    }

    fn advance_generation(&mut self) {
        self.generation += 1;
        self.wake_waiters(AfterFill::CheckCache);
    }
}

#[derive(Clone, Copy)]
enum AfterFill {
    CheckCache,
    FetchIndependently,
}

pub enum HttpLookup<'a> {
    Hit(Arc<CachedResponse>),
    Miss(PendingHttpFill<'a>),
}

pub struct PendingHttpFill<'a> {
    cache: &'a CacheLayer,
    key: &'a str,
    shard: &'a FillShard,
    generation: u64,
    notify_waiters: Option<AfterFill>,
}

impl PendingHttpFill<'_> {
    pub fn store(self, value: CachedResponse) {
        let mut fills = self.shard.lock();
        let entry = fills.get_mut(self.key).expect("registered HTTP fill");
        if entry.generation == self.generation {
            self.cache.insert(self.key.to_owned(), value);
            // An independent fetch can also produce the first reusable response.
            entry.advance_generation();
        }
    }

    /// Each waiter must send its own request when this response cannot be shared.
    pub fn skip_storage(mut self) {
        if let Some(action) = &mut self.notify_waiters {
            *action = AfterFill::FetchIndependently;
        }
    }
}

impl Drop for PendingHttpFill<'_> {
    fn drop(&mut self) {
        let mut fills = self.shard.lock();
        let entry = fills.get_mut(self.key).expect("registered HTTP fill");
        if entry.generation == self.generation {
            if let Some(action) = self.notify_waiters {
                entry.wake_waiters(action);
            }
        }
        entry.count -= 1;
        if entry.count == 0 {
            fills.remove(self.key);
        }
    }
}

/// Result of a cache lookup, including comparison cache info.
pub struct CacheLookup {
    pub value: Option<Arc<CachedResponse>>,
    pub comparison_hit: bool,
}

impl CacheLookup {
    pub fn is_hit(&self) -> bool {
        self.value.is_some()
    }
}

/// Parse Cache-Control header to determine cacheability and TTL.
pub fn parse_cache_control(value: &str) -> CacheControl {
    let mut result = CacheControl {
        cacheable: true,
        max_age: None,
    };

    let mut max_age = None;
    let mut shared_max_age = None;
    for directive in value.split(',') {
        let (name, argument) = directive
            .trim()
            .split_once('=')
            .map_or((directive.trim(), None), |(name, value)| {
                (name.trim(), Some(value.trim().trim_matches('"')))
            });
        if ["no-store", "no-cache", "private"]
            .iter()
            .any(|candidate| name.eq_ignore_ascii_case(candidate))
        {
            result.cacheable = false;
        }
        if name.eq_ignore_ascii_case("max-age") || name.eq_ignore_ascii_case("s-maxage") {
            let target = if name.eq_ignore_ascii_case("s-maxage") {
                &mut shared_max_age
            } else {
                &mut max_age
            };
            match argument.and_then(|value| value.parse::<u64>().ok()) {
                Some(seconds) if target.is_none() => *target = Some(Duration::from_secs(seconds)),
                _ => result.cacheable = false, // Invalid or duplicate freshness is unsafe to reuse.
            }
        }
    }
    result.max_age = shared_max_age.or(max_age);

    result
}

pub struct CacheControl {
    pub cacheable: bool,
    pub max_age: Option<Duration>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cache() -> CacheLayer {
        CacheLayer::new("sieve", Some("lru"), 1024, Duration::from_secs(60), 1024)
    }

    fn miss(lookup: HttpLookup<'_>) -> PendingHttpFill<'_> {
        match lookup {
            HttpLookup::Miss(fill) => fill,
            HttpLookup::Hit(_) => panic!("expected a cold cache"),
        }
    }

    #[tokio::test]
    async fn canceled_leader_wakes_a_replacement_and_releases_idle_keys() {
        let cache = cache();
        let first = miss(cache.lookup_http("item").await);
        let mut second = std::pin::pin!(cache.lookup_http("item"));
        let mut third = std::pin::pin!(cache.lookup_http("item"));
        assert!(futures_util::poll!(&mut second).is_pending());
        assert!(futures_util::poll!(&mut third).is_pending());
        let other = miss(cache.lookup_http("other").await);

        drop(first);
        let replacement = miss(
            tokio::time::timeout(Duration::from_secs(1), second)
                .await
                .unwrap(),
        );
        assert!(futures_util::poll!(&mut third).is_pending());
        cache.invalidate_http("other");
        let value = cache.build_response(200, vec![], Bytes::from_static(b"item"), None);
        replacement.store(value.clone());
        other.store(value);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), third)
                .await
                .unwrap(),
            HttpLookup::Hit(_)
        ));
        drop(miss(cache.lookup_http("abandoned").await));
        assert!(cache
            .pending_fills
            .iter()
            .all(|shard| shard.lock().is_empty()));
        assert!(!cache.get("other").is_hit());
    }

    #[tokio::test]
    async fn a_pass_through_releases_all_waiters_and_their_responses_can_still_be_cached() {
        let cache = cache();
        let first = miss(cache.lookup_http("item").await);
        let mut second = std::pin::pin!(cache.lookup_http("item"));
        let mut third = std::pin::pin!(cache.lookup_http("item"));
        assert!(futures_util::poll!(&mut second).is_pending());
        assert!(futures_util::poll!(&mut third).is_pending());
        first.skip_storage();

        let (second, third) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(second, third)
        })
        .await
        .unwrap();
        let later_leader = miss(cache.lookup_http("item").await);
        let mut later_waiter = std::pin::pin!(cache.lookup_http("item"));
        assert!(futures_util::poll!(&mut later_waiter).is_pending());
        miss(second).skip_storage();
        miss(third).store(cache.build_response(200, vec![], Bytes::from_static(b"public"), None));
        let served = tokio::time::timeout(Duration::from_secs(1), later_waiter)
            .await
            .unwrap();
        assert!(matches!(served, HttpLookup::Hit(value) if value.body == "public"));
        later_leader.store(cache.build_response(200, vec![], Bytes::from_static(b"late"), None));
        assert_eq!(cache.get("item").value.unwrap().body, "public");
        assert!(cache
            .pending_fills
            .iter()
            .all(|shard| shard.lock().is_empty()));
    }

    #[test]
    fn primary_hit_populates_a_shadow_miss_without_extra_statistics() {
        let cache = cache();
        cache.insert(
            "key".into(),
            cache.build_response(200, vec![], Bytes::from_static(b"value"), None),
        );
        cache.comparison.as_ref().unwrap().remove("key");
        let lookup = cache.get("key");
        assert!(lookup.is_hit());
        assert!(!lookup.comparison_hit);
        let stats = cache.comparison_stats().unwrap();
        assert_eq!((stats.hits, stats.misses, stats.current_size), (0, 1, 1));
        assert!(cache.get("key").comparison_hit);
    }

    #[test]
    fn primary_miss_does_not_replace_a_shadow_hit_or_count_an_extra_lookup() {
        let cache = cache();
        cache.insert(
            "key".into(),
            cache.build_response(200, vec![], Bytes::from_static(b"old"), None),
        );
        cache.primary.remove("key");
        let lookup = cache.get("key");
        assert!(!lookup.is_hit());
        assert!(lookup.comparison_hit);
        cache.insert(
            "key".into(),
            cache.build_response(200, vec![], Bytes::from_static(b"fresh"), None),
        );
        let comparison = cache.comparison.as_ref().unwrap();
        assert_eq!((comparison.stats().hits, comparison.stats().misses), (1, 0));
        assert_eq!(comparison.get("key").unwrap().body, "old");
    }

    #[test]
    fn bench_mode_does_not_populate_or_touch_shadow_cache() {
        let cache = cache();
        cache.set_mode(CacheMode::Bench);
        cache.insert(
            "key".into(),
            cache.build_response(200, vec![], Bytes::from_static(b"value"), None),
        );
        cache.get("key");
        let stats = cache.comparison_stats().unwrap();
        assert_eq!((stats.hits, stats.misses, stats.current_size), (0, 0, 0));
    }
}
