//! Short-lived, single-use pairing codes redeemed at `GET /auth/connect/{code}`.
//!
//! Codes are 16 random bytes encoded as unpadded base64url, live for five minutes, and are capped at 1000 live
//! entries (oldest inserted evicted first). Consumption is atomic under a mutex. Codes are never logged.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use rand::RngCore;

/// Lifetime of an issued pairing code, in seconds (five minutes, matching the TypeScript server).
pub const PAIRING_TTL_SECONDS: u64 = 5 * 60;
pub const PAIRING_TTL: Duration = Duration::from_secs(PAIRING_TTL_SECONDS);
/// Maximum number of live codes kept at once.
pub const PAIRING_CAPACITY: usize = 1_000;

/// A freshly issued pairing code and its remaining lifetime in seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedCode {
    pub code: String,
    pub expires_in: u64,
}

#[derive(Default)]
struct State {
    codes: HashMap<String, Instant>,
    order: VecDeque<String>,
}

/// Bounded, expiring, single-use pairing-code store.
#[derive(Clone, Default)]
pub struct PairingService {
    state: Arc<Mutex<State>>,
}

impl PairingService {
    pub fn new() -> Self {
        Self::default()
    }

    /// Issue a code valid for the default five minutes.
    pub fn issue(&self) -> IssuedCode {
        self.issue_with_ttl(PAIRING_TTL)
    }

    /// Issue a code with a custom lifetime. Intended for tests; the HTTP API always uses [`Self::issue`].
    pub fn issue_with_ttl(&self, ttl: Duration) -> IssuedCode {
        let now = Instant::now();
        let mut state = self.lock();
        cleanup(&mut state, now);

        let code = loop {
            let candidate = random_code();
            if !state.codes.contains_key(&candidate) {
                break candidate;
            }
        };

        while state.codes.len() >= PAIRING_CAPACITY {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            state.codes.remove(&oldest);
        }
        state.codes.insert(code.clone(), now + ttl);
        state.order.push_back(code.clone());
        IssuedCode {
            code,
            expires_in: ttl.as_secs(),
        }
    }

    /// Consume a code if it exists and has not expired. Returns `false` for unknown, expired, or already-used codes.
    pub fn consume(&self, code: &str) -> bool {
        let now = Instant::now();
        let mut state = self.lock();
        cleanup(&mut state, now);
        if state.codes.remove(code).is_none() {
            return false;
        }
        state.order.retain(|entry| entry != code);
        true
    }

    /// Number of live (unexpired) codes; useful for tests and diagnostics.
    pub fn len(&self) -> usize {
        let now = Instant::now();
        let mut state = self.lock();
        cleanup(&mut state, now);
        state.codes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn random_code() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn cleanup(state: &mut State, now: Instant) {
    let State { codes, order } = state;
    codes.retain(|_, expires_at| *expires_at > now);
    order.retain(|code| codes.contains_key(code));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issues_16_byte_base64url_codes_with_five_minute_ttl() {
        let service = PairingService::new();
        let first = service.issue();
        let second = service.issue();
        assert_eq!(first.expires_in, 300);
        assert_eq!(first.code.len(), 22);
        assert!(
            first
                .code
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        assert_ne!(first.code, second.code);
    }

    #[test]
    fn consume_is_single_use() {
        let service = PairingService::new();
        let issued = service.issue();
        assert!(service.consume(&issued.code));
        assert!(!service.consume(&issued.code));
        assert!(!service.consume("unknown"));
        assert!(service.is_empty());
    }

    #[test]
    fn expired_codes_are_rejected_and_cleaned_up() {
        let service = PairingService::new();
        let issued = service.issue_with_ttl(Duration::ZERO);
        assert!(!service.consume(&issued.code));
        assert_eq!(service.len(), 0);

        let short = service.issue_with_ttl(Duration::from_millis(5));
        std::thread::sleep(Duration::from_millis(15));
        assert!(!service.consume(&short.code));
    }

    #[test]
    fn capacity_is_bounded_and_evicts_oldest() {
        let service = PairingService::new();
        let first = service.issue();
        let mut last = first.clone();
        for _ in 1..PAIRING_CAPACITY {
            last = service.issue();
        }
        assert_eq!(service.len(), PAIRING_CAPACITY);
        let overflow = service.issue();
        assert_eq!(service.len(), PAIRING_CAPACITY);
        assert!(!service.consume(&first.code));
        assert!(service.consume(&overflow.code));
        assert!(service.consume(&last.code));
    }
}
