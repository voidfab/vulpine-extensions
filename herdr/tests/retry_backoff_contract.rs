use vulpine_herdr::retry_backoff::{
    classify_stop_failure, compute_backoff_delay_ms, RetryDecision, RetryPolicy, RetryState,
    StopFailureKind, StopReason, MAX_ALLOWED_ATTEMPTS, MAX_ALLOWED_DELAY_MS, MAX_JITTER_BPS,
};

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + (self.next_u64() % (hi - lo + 1))
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next_u64() as usize) % items.len()]
    }
}

#[test]
fn classify_all_stop_failure_kinds_and_transient_flags() {
    let cases = [
        (
            Some("rate_limit_error"),
            "HTTP 429 Too Many Requests",
            StopFailureKind::RateLimited,
            true,
        ),
        (
            Some("overloaded_error"),
            "API 529 overloaded",
            StopFailureKind::Overloaded,
            true,
        ),
        (
            Some("api_error"),
            "503 Service Unavailable",
            StopFailureKind::ServerError5xx,
            true,
        ),
        (
            Some("ETIMEDOUT"),
            "socket connection timed out",
            StopFailureKind::NetworkTimeout,
            true,
        ),
        (
            Some("authentication_error"),
            "401 unauthorized",
            StopFailureKind::AuthExpired,
            false,
        ),
        (
            Some("billing_error"),
            "credit balance is too low",
            StopFailureKind::BudgetExhausted,
            false,
        ),
        (
            Some("invalid_request_error"),
            "400 prompt is too long",
            StopFailureKind::InvalidRequest,
            false,
        ),
        (
            None,
            "mysterious unclassified failure",
            StopFailureKind::Unknown,
            false,
        ),
    ];

    for (code, msg, expected, transient) in cases {
        let actual = classify_stop_failure(code, msg);
        assert_eq!(actual, expected, "code={code:?} msg={msg:?}");
        assert_eq!(actual.is_transient(), transient);
    }
}

#[test]
fn classify_sanitizes_control_ansi_bidi_and_fails_closed() {
    assert_eq!(
        classify_stop_failure(
            Some("\x1b[31mrate_limit_error\x1b[0m"),
            "Retry after 429; \x1b]0;title\x07authentication_error token expired"
        ),
        StopFailureKind::AuthExpired
    );
    assert_eq!(
        classify_stop_failure(
            Some("429"),
            "throttled because credit\u{200B}_balance is empty"
        ),
        StopFailureKind::BudgetExhausted
    );
    assert_eq!(
        classify_stop_failure(
            None,
            "invalid_request_error: timeout parameter must be positive"
        ),
        StopFailureKind::InvalidRequest
    );
    assert_eq!(
        classify_stop_failure(None, "HTTP \u{202E}4\x000\x001\u{202C}"),
        StopFailureKind::AuthExpired
    );
    assert_eq!(
        classify_stop_failure(None, "request_id=40199 latency=5000ms"),
        StopFailureKind::Unknown
    );
    let huge = format!("{}429", "x".repeat(20_000));
    assert_eq!(classify_stop_failure(None, &huge), StopFailureKind::Unknown);
}

#[test]
fn exponential_backoff_cap_and_zero_jitter_exactness() {
    let policy = RetryPolicy {
        base_delay_ms: 1_000,
        max_delay_ms: 5_000,
        max_attempts: 6,
        cooldown_reset_ms: 60_000,
        max_jitter_bps: 0,
    };
    let mut state = RetryState::new(policy);
    let expected = [1_000, 2_000, 4_000, 5_000, 5_000, 5_000];
    let mut now = 10_000;

    for (idx, exp) in expected.iter().enumerate() {
        let decision = state.next_decision(StopFailureKind::RateLimited, now, 42);
        match decision {
            RetryDecision::Schedule {
                attempt,
                delay_ms,
                resume_at_ms,
                prompt,
            } => {
                assert_eq!(attempt, (idx + 1) as u32);
                assert_eq!(delay_ms, *exp);
                assert_eq!(resume_at_ms, now + *exp);
                assert!(prompt.contains("rate_limited"));
                assert!(!prompt.chars().any(char::is_control));
            }
            other => panic!("expected Schedule on attempt {}, got {other:?}", idx + 1),
        }
        now += 100;
    }

    assert_eq!(
        state.next_decision(StopFailureKind::RateLimited, now, 42),
        RetryDecision::Stop {
            reason: StopReason::MaxAttemptsExhausted
        }
    );
    assert!(state.pending().is_none());
}

#[test]
fn permanent_and_unknown_errors_stop_immediately_without_scheduling() {
    let permanent_cases = [
        (
            StopFailureKind::AuthExpired,
            StopReason::PermanentFailure(StopFailureKind::AuthExpired),
        ),
        (
            StopFailureKind::BudgetExhausted,
            StopReason::PermanentFailure(StopFailureKind::BudgetExhausted),
        ),
        (
            StopFailureKind::InvalidRequest,
            StopReason::PermanentFailure(StopFailureKind::InvalidRequest),
        ),
        (StopFailureKind::Unknown, StopReason::UnknownFailure),
    ];

    for (kind, expected_reason) in permanent_cases {
        let mut state = RetryState::new(RetryPolicy::default());
        assert_eq!(
            state.next_decision(kind, 1_000, 7),
            RetryDecision::Stop {
                reason: expected_reason
            }
        );
        assert_eq!(state.attempts(), 0);
        assert!(state.pending().is_none());
    }
}

#[test]
fn manual_prompt_cancellation_blocks_stale_timers_and_future_retries() {
    let policy = RetryPolicy {
        base_delay_ms: 2_000,
        max_delay_ms: 10_000,
        max_attempts: 4,
        cooldown_reset_ms: 30_000,
        max_jitter_bps: 0,
    };
    let mut state = RetryState::new(policy);

    let scheduled_resume = match state.next_decision(StopFailureKind::Overloaded, 1_000, 99) {
        RetryDecision::Schedule { resume_at_ms, .. } => resume_at_ms,
        other => panic!("expected Schedule, got {other:?}"),
    };
    let stale_gen = state.generation();
    assert!(state.is_timer_valid(stale_gen, scheduled_resume));

    state.cancel_on_manual_prompt(1_500);
    assert!(state.is_cancelled());
    assert!(state.pending().is_none());
    assert!(!state.is_timer_valid(stale_gen, scheduled_resume));
    assert!(state.take_due(scheduled_resume).is_none());

    // Healthy progress during a human session must not silently undo manual cancellation.
    assert!(!state.record_healthy_progress(5_000));
    assert!(!state.record_healthy_progress(50_000));
    assert_eq!(
        state.next_decision(StopFailureKind::RateLimited, 60_000, 99),
        RetryDecision::Stop {
            reason: StopReason::CancelledByManualPrompt
        }
    );

    // Explicit rearm restores unattended auto-continue with clean attempt count.
    assert!(state.rearm_after_manual_prompt(61_000));
    assert!(!state.is_cancelled());
    assert_eq!(state.attempts(), 0);
    assert!(matches!(
        state.next_decision(StopFailureKind::NetworkTimeout, 62_000, 99),
        RetryDecision::Schedule { attempt: 1, .. }
    ));
}

#[test]
fn cooldown_reset_requires_sustained_healthy_progress() {
    let policy = RetryPolicy {
        base_delay_ms: 1_000,
        max_delay_ms: 120_000,
        max_attempts: 5,
        cooldown_reset_ms: 30_000,
        max_jitter_bps: 0,
    };
    let mut state = RetryState::new(policy);

    assert!(matches!(
        state.next_decision(StopFailureKind::ServerError5xx, 1_000, 1),
        RetryDecision::Schedule { attempt: 1, .. }
    ));
    assert!(matches!(
        state.next_decision(StopFailureKind::ServerError5xx, 5_000, 2),
        RetryDecision::Schedule { attempt: 2, .. }
    ));

    // Even if a long wall-clock gap passes after failure, first healthy tick only starts cooldown.
    assert!(!state.record_healthy_progress(100_000));
    assert_eq!(state.attempts(), 2);
    assert!(state.pending().is_none());

    assert!(!state.record_healthy_progress(129_999));
    assert_eq!(state.attempts(), 2);

    assert!(state.record_healthy_progress(130_000));
    assert_eq!(state.attempts(), 0);

    // Next transient failure starts back at attempt 1.
    assert!(matches!(
        state.next_decision(StopFailureKind::ServerError5xx, 131_000, 3),
        RetryDecision::Schedule {
            attempt: 1,
            delay_ms: 1_000,
            ..
        }
    ));
}

#[test]
fn overflow_clock_skew_and_invalid_policy_fail_closed() {
    let bad_policies = [
        RetryPolicy {
            base_delay_ms: 0,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            base_delay_ms: 5_000,
            max_delay_ms: 4_000,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            max_delay_ms: MAX_ALLOWED_DELAY_MS + 1,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            max_attempts: 0,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            max_attempts: MAX_ALLOWED_ATTEMPTS + 1,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            cooldown_reset_ms: 0,
            ..RetryPolicy::default()
        },
        RetryPolicy {
            max_jitter_bps: MAX_JITTER_BPS + 1,
            ..RetryPolicy::default()
        },
    ];
    for p in bad_policies {
        assert!(!p.is_valid());
        assert!(compute_backoff_delay_ms(&p, 1, 0).is_none());
        let mut s = RetryState::new(p);
        assert_eq!(
            s.next_decision(StopFailureKind::RateLimited, 1_000, 0),
            RetryDecision::Stop {
                reason: StopReason::InvalidPolicy
            }
        );
    }

    // Attempt > 64 shift overflow safety.
    let high_attempt_policy = RetryPolicy {
        base_delay_ms: 500,
        max_delay_ms: 60_000,
        max_attempts: MAX_ALLOWED_ATTEMPTS,
        cooldown_reset_ms: 10_000,
        max_jitter_bps: 2_500,
    };
    let delay = compute_backoff_delay_ms(&high_attempt_policy, u32::MAX, 123).unwrap();
    assert!((60_000..=75_000).contains(&delay));

    // Clock regression preserves watermark and fails closed.
    let mut state = RetryState::new(RetryPolicy::default());
    assert!(matches!(
        state.next_decision(StopFailureKind::RateLimited, 10_000, 1),
        RetryDecision::Schedule { attempt: 1, .. }
    ));
    assert_eq!(
        state.next_decision(StopFailureKind::RateLimited, 9_999, 2),
        RetryDecision::Stop {
            reason: StopReason::ClockRegression
        }
    );
    assert!(state.pending().is_none());
    assert!(!state.record_healthy_progress(9_999));

    // Timestamp addition overflow fails closed without premature resume.
    let mut near_max = RetryState::new(RetryPolicy::default());
    assert_eq!(
        near_max.next_decision(StopFailureKind::RateLimited, u64::MAX - 10, 5),
        RetryDecision::Stop {
            reason: StopReason::ClockOverflow
        }
    );
    assert!(near_max.pending().is_none());
}

#[test]
fn property_256_trials_splitmix64_backoff_jitter_cancellation_and_cooldown() {
    let mut rng = SplitMix64(0x3630_3D14_F014_BEEF);
    let all_kinds = [
        StopFailureKind::RateLimited,
        StopFailureKind::Overloaded,
        StopFailureKind::ServerError5xx,
        StopFailureKind::NetworkTimeout,
        StopFailureKind::AuthExpired,
        StopFailureKind::BudgetExhausted,
        StopFailureKind::InvalidRequest,
        StopFailureKind::Unknown,
    ];

    for trial in 0..256u64 {
        let base_delay_ms = rng.range(10, 5_000);
        let max_delay_ms = rng.range(base_delay_ms, 600_000);
        let max_attempts = rng.range(1, 20) as u32;
        let cooldown_reset_ms = rng.range(500, 120_000);
        let max_jitter_bps = rng.range(0, u64::from(MAX_JITTER_BPS)) as u16;
        let policy = RetryPolicy {
            base_delay_ms,
            max_delay_ms,
            max_attempts,
            cooldown_reset_ms,
            max_jitter_bps,
        };
        assert!(policy.is_valid(), "trial {trial} policy must be valid");

        let mut state = RetryState::new(policy);
        let mut now_ms = rng.range(0, 1_000_000);
        let mut model_cancelled = false;
        let mut last_valid_gen: Option<u64> = None;

        for _step in 0..32 {
            let op = rng.next_u64() % 10;
            match op {
                0..=5 => {
                    let kind = *rng.pick(&all_kinds);
                    let seed = rng.next_u64();
                    let regressed = rng.next_u64().is_multiple_of(12) && now_ms > 0;
                    let ts = if regressed {
                        now_ms - rng.range(1, now_ms.min(500))
                    } else {
                        now_ms = now_ms.saturating_add(rng.range(0, 20_000));
                        now_ms
                    };
                    let attempts_before = state.attempts();
                    let decision = state.next_decision(kind, ts, seed);

                    if model_cancelled {
                        assert_eq!(
                            decision,
                            RetryDecision::Stop {
                                reason: StopReason::CancelledByManualPrompt
                            }
                        );
                        assert!(state.pending().is_none());
                    } else if regressed && attempts_before > 0 {
                        assert_eq!(
                            decision,
                            RetryDecision::Stop {
                                reason: StopReason::ClockRegression
                            }
                        );
                        assert!(state.pending().is_none());
                    } else if !kind.is_transient() {
                        let expected = if kind == StopFailureKind::Unknown {
                            StopReason::UnknownFailure
                        } else {
                            StopReason::PermanentFailure(kind)
                        };
                        if !regressed {
                            assert_eq!(decision, RetryDecision::Stop { reason: expected });
                        }
                        assert!(state.pending().is_none());
                        assert_eq!(state.attempts(), attempts_before);
                    } else if !regressed {
                        if attempts_before >= max_attempts {
                            assert_eq!(
                                decision,
                                RetryDecision::Stop {
                                    reason: StopReason::MaxAttemptsExhausted
                                }
                            );
                            assert!(state.pending().is_none());
                        } else {
                            match decision {
                                RetryDecision::Schedule {
                                    attempt,
                                    delay_ms,
                                    resume_at_ms,
                                    prompt,
                                } => {
                                    assert_eq!(attempt, attempts_before + 1);
                                    let shift = attempt - 1;
                                    let exp = if shift >= 64 {
                                        max_delay_ms
                                    } else {
                                        base_delay_ms
                                            .saturating_mul(1u64 << shift)
                                            .min(max_delay_ms)
                                    };
                                    let max_jitter =
                                        ((u128::from(exp) * u128::from(max_jitter_bps)) / 10_000)
                                            as u64;
                                    assert!(
                                        delay_ms >= exp && delay_ms <= exp + max_jitter,
                                        "trial {trial}: delay {delay_ms} outside [{exp}, {}]",
                                        exp + max_jitter
                                    );
                                    assert_eq!(resume_at_ms, ts + delay_ms);
                                    assert!(!prompt.is_empty());
                                    assert!(!prompt.chars().any(char::is_control));
                                    assert_eq!(
                                        Some(delay_ms),
                                        compute_backoff_delay_ms(&policy, attempt, seed)
                                    );
                                    last_valid_gen = Some(state.generation());
                                }
                                other => panic!("trial {trial}: expected Schedule, got {other:?}"),
                            }
                        }
                    }
                }
                6 => {
                    now_ms = now_ms.saturating_add(rng.range(0, 5_000));
                    let stale_gen = last_valid_gen;
                    state.cancel_on_manual_prompt(now_ms);
                    model_cancelled = true;
                    assert!(state.pending().is_none());
                    if let Some(g) = stale_gen {
                        assert!(!state.is_timer_valid(g, now_ms.saturating_add(max_delay_ms * 2)));
                    }
                    assert!(state
                        .take_due(now_ms.saturating_add(max_delay_ms * 2))
                        .is_none());
                }
                7 => {
                    now_ms = now_ms.saturating_add(rng.range(0, cooldown_reset_ms * 2));
                    let _ = state.record_healthy_progress(now_ms);
                    assert!(state.pending().is_none());
                    assert_eq!(state.is_cancelled(), model_cancelled);
                }
                8 => {
                    if let Some(p) = state.pending().cloned() {
                        now_ms = p.resume_at_ms;
                        let taken = state.take_due(now_ms);
                        assert_eq!(taken.as_ref(), Some(&p));
                        assert!(state.pending().is_none());
                    }
                }
                _ => {
                    if model_cancelled {
                        now_ms = now_ms.saturating_add(rng.range(1, 5_000));
                        assert!(state.rearm_after_manual_prompt(now_ms));
                        model_cancelled = false;
                        assert_eq!(state.attempts(), 0);
                    }
                }
            }
            assert!(state.attempts() <= max_attempts);
        }
    }
}
