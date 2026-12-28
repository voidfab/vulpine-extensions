//! Pure-Rust `StopFailure` capped-backoff auto-continue state machine for unattended herdr panes.

pub const MIN_BASE_DELAY_MS: u64 = 1;
pub const MAX_ALLOWED_DELAY_MS: u64 = 3_600_000;
pub const MAX_ALLOWED_ATTEMPTS: u32 = 128;
pub const MAX_JITTER_BPS: u16 = 10_000;

const MAX_CLASSIFY_CHARS: usize = 8_192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopFailureKind {
    RateLimited,
    Overloaded,
    ServerError5xx,
    NetworkTimeout,
    AuthExpired,
    BudgetExhausted,
    InvalidRequest,
    Unknown,
}

impl StopFailureKind {
    pub fn is_transient(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Overloaded | Self::ServerError5xx | Self::NetworkTimeout
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::Overloaded => "overloaded",
            Self::ServerError5xx => "server_error_5xx",
            Self::NetworkTimeout => "network_timeout",
            Self::AuthExpired => "auth_expired",
            Self::BudgetExhausted => "budget_exhausted",
            Self::InvalidRequest => "invalid_request",
            Self::Unknown => "unknown",
        }
    }
}

pub fn classify_stop_failure(code: Option<&str>, message: &str) -> StopFailureKind {
    let clean_code = code.map(sanitize_ascii_lower).unwrap_or_default();
    let clean_msg = sanitize_ascii_lower(message);

    // Fail-closed: permanent failure signals always take precedence over transient keywords.
    if is_auth_expired(&clean_code, &clean_msg) {
        return StopFailureKind::AuthExpired;
    }
    if is_budget_exhausted(&clean_code, &clean_msg) {
        return StopFailureKind::BudgetExhausted;
    }
    if is_invalid_request(&clean_code, &clean_msg) {
        return StopFailureKind::InvalidRequest;
    }
    if is_rate_limited(&clean_code, &clean_msg) {
        return StopFailureKind::RateLimited;
    }
    if is_overloaded(&clean_code, &clean_msg) {
        return StopFailureKind::Overloaded;
    }
    if is_server_error_5xx(&clean_code, &clean_msg) {
        return StopFailureKind::ServerError5xx;
    }
    if is_network_timeout(&clean_code, &clean_msg) {
        return StopFailureKind::NetworkTimeout;
    }
    StopFailureKind::Unknown
}

fn is_auth_expired(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "401",
        "403",
        "authentication_error",
        "permission_error",
        "auth_expired",
        "unauthorized",
        "forbidden",
        "invalid_api_key",
        "token_expired",
        "expired_token",
        "oauth_expired",
        "credential_expired",
        "session_expired",
        "auth_failed",
    ];
    const SUBSTRINGS: &[&str] = &[
        "authentication",
        "unauthorized",
        "forbidden",
        "invalid api key",
        "invalid_api_key",
        "api key expired",
        "token expired",
        "token has expired",
        "oauth",
        "re-authenticate",
        "reauthenticate",
        "login required",
        "not logged in",
        "permission_error",
        "permission denied",
        "access denied",
        "credentials expired",
        "invalid credentials",
        "auth failed",
        "auth_failed",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_budget_exhausted(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "402",
        "billing_error",
        "budget_exhausted",
        "insufficient_quota",
        "quota_exceeded",
        "credit_exhausted",
        "spending_limit",
        "payment_required",
    ];
    const SUBSTRINGS: &[&str] = &[
        "billing",
        "credit balance",
        "credit_balance",
        "insufficient_quota",
        "insufficient quota",
        "insufficient credits",
        "quota exceeded",
        "quota_exceeded",
        "budget exhausted",
        "budget_exhausted",
        "spending limit",
        "spend limit",
        "usage limit",
        "payment required",
        "out of credits",
        "no credits",
        "credits exhausted",
        "credit_exhausted",
        "account balance",
        "max_budget",
        "max budget",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_invalid_request(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "400",
        "404",
        "413",
        "422",
        "invalid_request_error",
        "invalid_request",
        "bad_request",
        "unprocessable_entity",
        "not_found_error",
        "request_too_large",
        "context_length_exceeded",
        "prompt_too_long",
    ];
    const SUBSTRINGS: &[&str] = &[
        "invalid_request",
        "invalid request",
        "bad request",
        "bad_request",
        "malformed",
        "context length",
        "context_length",
        "prompt is too long",
        "prompt too long",
        "too many tokens",
        "maximum context",
        "unprocessable",
        "schema validation",
        "invalid parameter",
        "unsupported model",
        "model not found",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_rate_limited(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "429",
        "rate_limit_error",
        "rate_limit",
        "rate_limited",
        "rate_limit_exceeded",
        "too_many_requests",
    ];
    const SUBSTRINGS: &[&str] = &[
        "rate_limit",
        "rate limit",
        "too many requests",
        "too_many_requests",
        "throttled",
        "retry-after",
        "retry after",
        "requests per minute",
        "tokens per minute",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_overloaded(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "529",
        "overloaded_error",
        "overloaded",
        "service_overloaded",
        "capacity_exceeded",
    ];
    const SUBSTRINGS: &[&str] = &["overloaded", "at capacity", "high demand", "server busy"];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_server_error_5xx(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "500",
        "502",
        "503",
        "504",
        "520",
        "521",
        "522",
        "523",
        "524",
        "api_error",
        "internal_server_error",
        "server_error",
        "bad_gateway",
        "service_unavailable",
    ];
    const SUBSTRINGS: &[&str] = &[
        "internal server error",
        "internal_server_error",
        "server_error",
        "api_error",
        "bad gateway",
        "service unavailable",
        "gateway timeout",
        "5xx",
        "upstream error",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn is_network_timeout(code: &str, msg: &str) -> bool {
    const TOKENS: &[&str] = &[
        "408",
        "network_timeout",
        "timeout",
        "request_timeout",
        "connect_timeout",
        "read_timeout",
        "etimedout",
        "econnreset",
        "econnrefused",
        "ehostunreach",
        "enetunreach",
        "epipe",
        "network_error",
        "connection_error",
        "connection_reset",
        "stream_interrupted",
    ];
    const SUBSTRINGS: &[&str] = &[
        "timed out",
        "timeout",
        "time out",
        "connection reset",
        "connection refused",
        "connection closed",
        "broken pipe",
        "network error",
        "network_error",
        "dns error",
        "socket hang up",
        "unexpected eof",
        "early eof",
        "tls handshake",
        "stream interrupted",
        "fetch failed",
    ];
    matches_any(code, msg, TOKENS, SUBSTRINGS)
}

fn matches_any(code: &str, msg: &str, tokens: &[&str], substrings: &[&str]) -> bool {
    tokens
        .iter()
        .any(|t| has_word_token(code, t) || has_word_token(msg, t))
        || substrings
            .iter()
            .any(|s| code.contains(s) || msg.contains(s))
}

fn has_word_token(haystack: &str, token: &str) -> bool {
    if token.is_empty() || haystack.len() < token.len() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(token) {
        let idx = start + rel;
        let end = idx + token.len();
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn is_bidi_or_zero_width(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

fn sanitize_ascii_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(256));
    let mut chars = input.chars().take(MAX_CLASSIFY_CHARS).peekable();
    let mut prev_space = true;
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if is_bidi_or_zero_width(c) {
            continue;
        }
        if c == ' ' || c == '\t' || c == '\n' || c == '\r' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
            continue;
        }
        if c.is_control() {
            continue;
        }
        out.push(c.to_ascii_lowercase());
        prev_space = false;
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    pub max_attempts: u32,
    pub cooldown_reset_ms: u64,
    pub max_jitter_bps: u16,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            base_delay_ms: 5_000,
            max_delay_ms: 300_000,
            max_attempts: 5,
            cooldown_reset_ms: 120_000,
            max_jitter_bps: 2_000,
        }
    }
}

impl RetryPolicy {
    pub fn is_valid(&self) -> bool {
        self.base_delay_ms >= MIN_BASE_DELAY_MS
            && self.max_delay_ms >= self.base_delay_ms
            && self.max_delay_ms <= MAX_ALLOWED_DELAY_MS
            && self.max_attempts >= 1
            && self.max_attempts <= MAX_ALLOWED_ATTEMPTS
            && self.cooldown_reset_ms >= 1
            && self.max_jitter_bps <= MAX_JITTER_BPS
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StopReason {
    PermanentFailure(StopFailureKind),
    UnknownFailure,
    MaxAttemptsExhausted,
    CancelledByManualPrompt,
    ClockRegression,
    ClockOverflow,
    InvalidPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RetryDecision {
    Schedule {
        attempt: u32,
        delay_ms: u64,
        resume_at_ms: u64,
        prompt: String,
    },
    Stop {
        reason: StopReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRetry {
    pub attempt: u32,
    pub delay_ms: u64,
    pub resume_at_ms: u64,
    pub generation: u64,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryState {
    policy: RetryPolicy,
    attempts: u32,
    cancelled_by_manual_prompt: bool,
    last_event_ms: Option<u64>,
    healthy_since_ms: Option<u64>,
    generation: u64,
    pending: Option<PendingRetry>,
}

impl RetryState {
    pub fn new(policy: RetryPolicy) -> Self {
        Self {
            policy,
            attempts: 0,
            cancelled_by_manual_prompt: false,
            last_event_ms: None,
            healthy_since_ms: None,
            generation: 0,
            pending: None,
        }
    }

    pub fn policy(&self) -> RetryPolicy {
        self.policy
    }

    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled_by_manual_prompt
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn pending(&self) -> Option<&PendingRetry> {
        self.pending.as_ref()
    }

    pub fn next_decision(
        &mut self,
        kind: StopFailureKind,
        now_ms: u64,
        jitter_seed: u64,
    ) -> RetryDecision {
        if !self.policy.is_valid() {
            self.pending = None;
            return RetryDecision::Stop {
                reason: StopReason::InvalidPolicy,
            };
        }
        if self.cancelled_by_manual_prompt {
            self.pending = None;
            return RetryDecision::Stop {
                reason: StopReason::CancelledByManualPrompt,
            };
        }
        if self.last_event_ms.is_some_and(|prev| now_ms < prev) {
            self.pending = None;
            return RetryDecision::Stop {
                reason: StopReason::ClockRegression,
            };
        }

        self.last_event_ms = Some(now_ms);
        self.healthy_since_ms = None;
        self.pending = None;

        if !kind.is_transient() {
            let reason = match kind {
                StopFailureKind::Unknown => StopReason::UnknownFailure,
                permanent => StopReason::PermanentFailure(permanent),
            };
            return RetryDecision::Stop { reason };
        }
        if self.attempts >= self.policy.max_attempts {
            return RetryDecision::Stop {
                reason: StopReason::MaxAttemptsExhausted,
            };
        }

        let next_attempt = self.attempts + 1;
        let Some(delay_ms) = compute_backoff_delay_ms(&self.policy, next_attempt, jitter_seed)
        else {
            return RetryDecision::Stop {
                reason: StopReason::InvalidPolicy,
            };
        };
        let Some(resume_at_ms) = now_ms.checked_add(delay_ms) else {
            return RetryDecision::Stop {
                reason: StopReason::ClockOverflow,
            };
        };

        self.attempts = next_attempt;
        self.generation = self.generation.wrapping_add(1);
        let prompt = auto_continue_prompt(kind, next_attempt, self.policy.max_attempts);
        self.pending = Some(PendingRetry {
            attempt: next_attempt,
            delay_ms,
            resume_at_ms,
            generation: self.generation,
            prompt: prompt.clone(),
        });

        RetryDecision::Schedule {
            attempt: next_attempt,
            delay_ms,
            resume_at_ms,
            prompt,
        }
    }

    pub fn cancel_on_manual_prompt(&mut self, now_ms: u64) {
        self.cancelled_by_manual_prompt = true;
        self.pending = None;
        self.healthy_since_ms = None;
        self.generation = self.generation.wrapping_add(1);
        if self.last_event_ms.is_none_or(|prev| now_ms >= prev) {
            self.last_event_ms = Some(now_ms);
        }
    }

    pub fn rearm_after_manual_prompt(&mut self, now_ms: u64) -> bool {
        if self.last_event_ms.is_some_and(|prev| now_ms < prev) {
            return false;
        }
        self.cancelled_by_manual_prompt = false;
        self.attempts = 0;
        self.pending = None;
        self.healthy_since_ms = None;
        self.generation = self.generation.wrapping_add(1);
        self.last_event_ms = Some(now_ms);
        true
    }

    pub fn record_healthy_progress(&mut self, now_ms: u64) -> bool {
        if !self.policy.is_valid() {
            return false;
        }
        if self.last_event_ms.is_some_and(|prev| now_ms < prev) {
            return false;
        }
        self.last_event_ms = Some(now_ms);
        self.pending = None;
        if self.cancelled_by_manual_prompt {
            return false;
        }

        let since = match self.healthy_since_ms {
            Some(t) => t,
            None => {
                self.healthy_since_ms = Some(now_ms);
                return false;
            }
        };

        if now_ms.saturating_sub(since) >= self.policy.cooldown_reset_ms && self.attempts > 0 {
            self.attempts = 0;
            return true;
        }
        false
    }

    pub fn is_timer_valid(&self, generation: u64, now_ms: u64) -> bool {
        if self.cancelled_by_manual_prompt || !self.policy.is_valid() {
            return false;
        }
        if self.last_event_ms.is_some_and(|prev| now_ms < prev) {
            return false;
        }
        self.pending
            .as_ref()
            .is_some_and(|p| p.generation == generation && now_ms >= p.resume_at_ms)
    }

    pub fn take_due(&mut self, now_ms: u64) -> Option<PendingRetry> {
        if self.cancelled_by_manual_prompt || !self.policy.is_valid() {
            self.pending = None;
            return None;
        }
        if self.last_event_ms.is_some_and(|prev| now_ms < prev) {
            return None;
        }
        let due = self
            .pending
            .as_ref()
            .is_some_and(|p| now_ms >= p.resume_at_ms);
        if !due {
            return None;
        }
        self.last_event_ms = Some(now_ms);
        self.pending.take()
    }
}

pub fn compute_backoff_delay_ms(
    policy: &RetryPolicy,
    attempt: u32,
    jitter_seed: u64,
) -> Option<u64> {
    if !policy.is_valid() || attempt == 0 {
        return None;
    }
    let shift = attempt.saturating_sub(1);
    let exp_delay = if shift >= 64 {
        policy.max_delay_ms
    } else {
        policy
            .base_delay_ms
            .saturating_mul(1u64 << shift)
            .min(policy.max_delay_ms)
    };
    let max_jitter = ((u128::from(exp_delay) * u128::from(policy.max_jitter_bps)) / 10_000) as u64;
    let jitter = if max_jitter == 0 {
        0
    } else {
        let mixed =
            splitmix64_step(jitter_seed ^ u64::from(attempt).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        mixed % (max_jitter + 1)
    };
    Some(exp_delay.saturating_add(jitter))
}

fn splitmix64_step(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn auto_continue_prompt(kind: StopFailureKind, attempt: u32, max_attempts: u32) -> String {
    format!(
        "Auto-continue after transient StopFailure ({}, retry {attempt}/{max_attempts}). Resume the interrupted task from the last verified state without repeating completed work.",
        kind.as_str()
    )
}
