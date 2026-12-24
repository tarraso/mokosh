//! Per-source admission control shared by the UDP and QUIC servers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

/// How often the bounded source table is scanned for idle buckets.
pub(super) const SOURCE_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);

/// Per-source admission limit for new sessions.
///
/// The limiter is enabled by default by the UDP and QUIC servers. Each valid
/// address-response from an endpoint without an existing session consumes one
/// token. Unvalidated HELLOs and existing sessions do not consume tokens.
#[derive(Debug, Clone)]
pub struct SessionRateLimitConfig {
    /// Steady-state number of new sessions allowed per second per source.
    pub max_new_sessions_per_second: u32,

    /// Maximum accumulated tokens and initial allowance for a new source.
    pub burst: u32,

    /// Maximum number of source buckets retained at once.
    pub max_tracked_sources: usize,

    /// Remove a source bucket after this long without a new-session attempt.
    pub source_idle_timeout: Duration,
}

impl Default for SessionRateLimitConfig {
    fn default() -> Self {
        Self {
            max_new_sessions_per_second: 10,
            burst: 20,
            max_tracked_sources: 65_536,
            source_idle_timeout: Duration::from_secs(10 * 60),
        }
    }
}

#[derive(Debug)]
pub(super) struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

impl TokenBucket {
    pub(super) fn new(burst: u32, now: Instant) -> Self {
        Self {
            tokens: burst as f64,
            last_refill: now,
            last_seen: now,
        }
    }

    pub(super) fn try_take(&mut self, config: &SessionRateLimitConfig, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last_refill);
        self.tokens = (self.tokens
            + elapsed.as_secs_f64() * config.max_new_sessions_per_second as f64)
            .min(config.burst as f64);
        self.last_refill = now;
        self.last_seen = now;

        if self.tokens < 1.0 {
            return false;
        }

        self.tokens -= 1.0;
        true
    }
}

#[derive(Debug)]
pub(super) struct SessionAdmissionLimiter {
    config: SessionRateLimitConfig,
    pub(super) buckets: HashMap<IpAddr, TokenBucket>,
    pub(super) next_cleanup: Instant,
}

impl SessionAdmissionLimiter {
    pub(super) fn new(config: SessionRateLimitConfig, now: Instant) -> Self {
        Self {
            config,
            buckets: HashMap::new(),
            next_cleanup: now + SOURCE_CLEANUP_INTERVAL,
        }
    }

    pub(super) fn try_acquire(&mut self, ip: IpAddr, now: Instant) -> bool {
        self.cleanup_if_due(now);
        let source = source_network(ip);

        if let Some(bucket) = self.buckets.get_mut(&source) {
            return bucket.try_take(&self.config, now);
        }

        if self.buckets.len() >= self.config.max_tracked_sources {
            return false;
        }

        let mut bucket = TokenBucket::new(self.config.burst, now);
        let accepted = bucket.try_take(&self.config, now);
        self.buckets.insert(source, bucket);
        accepted
    }

    fn cleanup_if_due(&mut self, now: Instant) {
        if now < self.next_cleanup {
            return;
        }

        let idle_timeout = self.config.source_idle_timeout;
        self.buckets
            .retain(|_, bucket| now.saturating_duration_since(bucket.last_seen) < idle_timeout);
        self.next_cleanup = now + SOURCE_CLEANUP_INTERVAL;
    }
}

pub(super) fn source_network(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(ipv4) => IpAddr::V4(ipv4),
        IpAddr::V6(ipv6) => {
            if let Some(ipv4) = ipv6.to_ipv4_mapped() {
                return IpAddr::V4(ipv4);
            }

            let mut octets = ipv6.octets();
            octets[8..].fill(0);
            IpAddr::V6(octets.into())
        }
    }
}
