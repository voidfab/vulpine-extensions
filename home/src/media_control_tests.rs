use std::collections::BTreeSet;

use super::*;

fn sample_samsung(id: &str, room: &str, label: &str, mac: [u8; 6]) -> EnrolledTvDevice {
    EnrolledTvDevice {
        device_id: id.to_string(),
        room: room.to_string(),
        label: label.to_string(),
        aliases: vec![format!("{room} screen")],
        protocol: TvProtocol::SamsungLocal,
        hardware_verified: false,
        host: "192.0.2.10".to_string(),
        client_key: Some("enrolled-key-alpha".to_string()),
        wol_enabled: true,
        wol_mac: Some(mac),
        enrolled_keys: [TvRemoteKey::Play, TvRemoteKey::Pause, TvRemoteKey::Mute]
            .into_iter()
            .collect(),
        enrolled_inputs: ["HDMI1".to_string(), "HDMI2".to_string()]
            .into_iter()
            .collect(),
        max_volume: 45,
        enrollment_revision: 1,
    }
}

fn sample_airplay(id: &str, room: &str, label: &str) -> EnrolledTvDevice {
    EnrolledTvDevice {
        device_id: id.to_string(),
        room: room.to_string(),
        label: label.to_string(),
        aliases: vec!["bedroom display".to_string()],
        protocol: TvProtocol::AirPlayReceiver,
        hardware_verified: false,
        host: "192.0.2.20".to_string(),
        client_key: Some("enrolled-key-beta".to_string()),
        wol_enabled: false,
        wol_mac: None,
        enrolled_keys: [TvRemoteKey::Play, TvRemoteKey::Pause]
            .into_iter()
            .collect(),
        enrolled_inputs: BTreeSet::new(),
        max_volume: 60,
        enrollment_revision: 1,
    }
}

fn sample_engine() -> TvControlEngine {
    let mut reg = TvEnrollmentRegistry::new();
    reg.enroll(sample_samsung(
        "living-room/tv",
        "Living Room",
        "Samsung TU700",
        [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
    ))
    .unwrap();
    reg.enroll(sample_airplay(
        "bedroom/airplay-tv",
        "Bedroom",
        "AirPlay Receiver",
    ))
    .unwrap();
    let policy = ApprovedFeedPolicy::with_allowed_hosts(["media.example.test", "192.0.2.50"]);
    TvControlEngine::new(reg, FeedSessionManager::new(policy))
}

#[test]
fn enrollment_allows_proven_protocols_and_refuses_unproven_unless_hardware_verified() {
    let mut reg = TvEnrollmentRegistry::new();
    let unproven = EnrolledTvDevice {
        device_id: "study/tv".to_string(),
        room: "Study".to_string(),
        label: "LG OLED".to_string(),
        aliases: vec![],
        protocol: TvProtocol::Unproven("webos".to_string()),
        hardware_verified: false,
        host: "192.0.2.30".to_string(),
        client_key: Some("enrolled-key-gamma".to_string()),
        wol_enabled: false,
        wol_mac: None,
        enrolled_keys: BTreeSet::new(),
        enrolled_inputs: BTreeSet::new(),
        max_volume: 50,
        enrollment_revision: 1,
    };
    let err = reg.enroll(unproven.clone()).unwrap_err();
    assert_eq!(
        err,
        MediaControlError::UnprovenProtocol {
            device_id: "study/tv".to_string(),
            protocol: "webos".to_string(),
        }
    );

    let mut verified = unproven;
    verified.hardware_verified = true;
    reg.enroll(verified).unwrap();
    assert!(reg.get("study/tv").is_some());
}

#[test]
fn enrollment_gate_refuses_missing_client_key_host_and_unenrolled_mac() {
    let mut reg = TvEnrollmentRegistry::new();

    let mut no_key = sample_samsung(
        "living-room/no-key",
        "Living Room",
        "No Key TV",
        [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xee],
    );
    no_key.client_key = Some("   ".to_string());
    assert_eq!(
        reg.enroll(no_key.clone()).unwrap_err(),
        MediaControlError::MissingClientKey {
            device_id: "living-room/no-key".to_string()
        }
    );

    let mut no_host = sample_samsung(
        "living-room/no-host",
        "Living Room",
        "No Host TV",
        [0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0xef],
    );
    no_host.host = "   ".to_string();
    assert_eq!(
        reg.enroll(no_host).unwrap_err(),
        MediaControlError::UnenrolledHost {
            device_id: "living-room/no-host".to_string()
        }
    );

    // Even if inserted unchecked into registry, command execution refuses before emitting a plan.
    reg.insert_unchecked(no_key).unwrap();
    let mut engine = TvControlEngine::new(
        reg,
        FeedSessionManager::new(ApprovedFeedPolicy::with_allowed_hosts([
            "media.example.test",
        ])),
    );
    assert_eq!(
        engine
            .execute("living-room/no-key", TvCommand::GetStatus, None, 1_000)
            .unwrap_err(),
        MediaControlError::MissingClientKey {
            device_id: "living-room/no-key".to_string()
        }
    );
    assert!(!engine.registry.contains_host("192.0.2.99"));
    assert!(!engine
        .registry
        .contains_mac([0x02, 0x99, 0x88, 0x77, 0x66, 0x55]));
}

#[test]
fn device_debug_output_never_leaks_client_key() {
    let dev = sample_samsung(
        "living-room/tv",
        "Living Room",
        "Samsung TU700",
        [0x02, 0x11, 0x22, 0x33, 0x44, 0x55],
    );
    let rendered = format!("{dev:?}");
    assert!(!rendered.contains("enrolled-key-alpha"));
    assert!(rendered.contains("client_key_enrolled: true"));
}

#[test]
fn resolution_reuses_alias_key_canonicalization_and_fails_closed_on_ambiguity() {
    let mut engine = sample_engine();

    let resolved = engine.registry.resolve("the living room TV").unwrap();
    assert_eq!(resolved.device_id, "living-room/tv");

    let by_alias = engine.registry.resolve("my Bedroom Display").unwrap();
    assert_eq!(by_alias.device_id, "bedroom/airplay-tv");

    let by_room = engine.registry.resolve("in the bedroom").unwrap();
    assert_eq!(by_room.device_id, "bedroom/airplay-tv");

    // Asking just for "the tv" matches both enrolled TVs and must fail closed.
    let err = engine.registry.resolve("the tv").unwrap_err();
    assert_eq!(
        err,
        MediaControlError::AmbiguousDevice {
            query: "the tv".to_string(),
            candidates: vec![
                "bedroom/airplay-tv".to_string(),
                "living-room/tv".to_string(),
            ],
        }
    );

    // Two TVs in the same room fail closed when addressed by room alone.
    engine
        .registry
        .enroll(sample_airplay(
            "living-room/secondary",
            "Living Room",
            "Secondary Display",
        ))
        .unwrap();
    let room_err = engine.registry.resolve("living room").unwrap_err();
    assert_eq!(
        room_err,
        MediaControlError::AmbiguousDevice {
            query: "living room".to_string(),
            candidates: vec![
                "living-room/secondary".to_string(),
                "living-room/tv".to_string(),
            ],
        }
    );
}

#[test]
fn read_only_commands_run_without_approval_and_mutating_commands_require_bound_single_use_token() {
    let mut engine = sample_engine();

    // Read-only queries succeed without approval.
    let status = engine
        .execute("living room tv", TvCommand::GetStatus, None, 1_000)
        .unwrap();
    assert!(matches!(
        status,
        TvExecutionPlan::StatusQuery { ref device_id, .. } if device_id == "living-room/tv"
    ));
    let feeds = engine
        .execute("living room tv", TvCommand::ListFeeds, None, 1_000)
        .unwrap();
    assert!(matches!(
        feeds,
        TvExecutionPlan::FeedsListed { ref sessions, .. } if sessions.is_empty()
    ));

    // Every mutating command refuses without an approval token.
    let mutating_cmds = [
        TvCommand::PowerOn,
        TvCommand::PowerOff,
        TvCommand::SetInput {
            input: "HDMI1".to_string(),
        },
        TvCommand::SetVolume { level: 20 },
        TvCommand::Mute { muted: true },
        TvCommand::StartFeed {
            uri: "https://media.example.test/live.m3u8".to_string(),
        },
        TvCommand::StopFeed {
            session_id: "feed-1".to_string(),
        },
    ];
    for cmd in mutating_cmds {
        let expected_kind = cmd.action_kind();
        assert_eq!(
            engine
                .execute("living-room/tv", cmd, None, 1_000)
                .unwrap_err(),
            MediaControlError::ApprovalRequired {
                device_id: "living-room/tv".to_string(),
                action: expected_kind,
            }
        );
    }

    // Valid token executes once, then replay is refused.
    let mute_cmd = TvCommand::Mute { muted: true };
    let token =
        WriteApprovalToken::for_command("appr-1", "living-room/tv", &mute_cmd, 1_000, 5_000);
    let plan = engine
        .execute("living room", mute_cmd.clone(), Some(&token), 2_000)
        .unwrap();
    assert_eq!(
        plan,
        TvExecutionPlan::MuteSet {
            device_id: "living-room/tv".to_string(),
            host: "192.0.2.10".to_string(),
            muted: true,
        }
    );
    assert_eq!(
        engine
            .execute("living room", mute_cmd, Some(&token), 2_100)
            .unwrap_err(),
        MediaControlError::ApprovalTokenReplayed {
            token_id: "appr-1".to_string(),
        }
    );
}

#[test]
fn approval_token_rejects_expired_wrong_device_wrong_action_wrong_target_and_stale_revision() {
    let mut engine = sample_engine();
    let vol_cmd = TvCommand::SetVolume { level: 25 };

    // Expired token.
    let expired = WriteApprovalToken::for_command("appr-exp", "living-room/tv", &vol_cmd, 100, 500);
    assert_eq!(
        engine
            .execute("living-room/tv", vol_cmd.clone(), Some(&expired), 500)
            .unwrap_err(),
        MediaControlError::ApprovalTokenExpired {
            token_id: "appr-exp".to_string(),
            now_ms: 500,
            expires_at_ms: 500,
        }
    );

    // Wrong device.
    let wrong_dev =
        WriteApprovalToken::for_command("appr-dev", "bedroom/airplay-tv", &vol_cmd, 100, 5_000);
    assert_eq!(
        engine
            .execute("living-room/tv", vol_cmd.clone(), Some(&wrong_dev), 200)
            .unwrap_err(),
        MediaControlError::ApprovalDeviceMismatch {
            expected: "living-room/tv".to_string(),
            actual: "bedroom/airplay-tv".to_string(),
        }
    );

    // Wrong action.
    let wrong_action = WriteApprovalToken::for_command(
        "appr-act",
        "living-room/tv",
        &TvCommand::PowerOff,
        100,
        5_000,
    );
    assert_eq!(
        engine
            .execute("living-room/tv", vol_cmd.clone(), Some(&wrong_action), 200)
            .unwrap_err(),
        MediaControlError::ApprovalActionMismatch {
            expected: TvActionKind::SetVolume,
            actual: TvActionKind::PowerOff,
        }
    );

    // Wrong target for same action.
    let wrong_target = WriteApprovalToken::for_command(
        "appr-tgt",
        "living-room/tv",
        &TvCommand::SetVolume { level: 30 },
        100,
        5_000,
    );
    assert_eq!(
        engine
            .execute("living-room/tv", vol_cmd.clone(), Some(&wrong_target), 200)
            .unwrap_err(),
        MediaControlError::ApprovalTargetMismatch {
            expected: "volume:25".to_string(),
            actual: "volume:30".to_string(),
        }
    );

    // Enrollment changed after approval.
    let mut rev_token =
        WriteApprovalToken::for_command("appr-rev", "living-room/tv", &vol_cmd, 100, 5_000);
    rev_token.enrollment_revision = Some(1);
    engine
        .registry
        .get_mut("living-room/tv")
        .unwrap()
        .enrollment_revision = 2;
    assert_eq!(
        engine
            .execute("living-room/tv", vol_cmd, Some(&rev_token), 200)
            .unwrap_err(),
        MediaControlError::EnrollmentChangedAfterApproval {
            device_id: "living-room/tv".to_string(),
            expected_revision: 1,
            current_revision: 2,
        }
    );
}

#[test]
fn wol_magic_packet_bytes_are_exact_and_invalid_or_unenrolled_macs_are_refused() {
    let mac = parse_mac("02:11:22:33:44:55").unwrap();
    let packet = build_wol_magic_packet(mac).unwrap();
    assert_eq!(packet.len(), 102);
    assert_eq!(&packet[..6], &[0xff; 6]);
    for i in 0..16 {
        let start = 6 + i * 6;
        assert_eq!(&packet[start..start + 6], &mac);
    }

    // Zero, broadcast, and multicast MACs are refused.
    assert!(matches!(
        build_wol_magic_packet([0x00; 6]),
        Err(MediaControlError::InvalidWolMac { .. })
    ));
    assert!(matches!(
        build_wol_magic_packet([0xff; 6]),
        Err(MediaControlError::InvalidWolMac { .. })
    ));
    assert!(matches!(
        build_wol_magic_packet([0x01, 0x11, 0x22, 0x33, 0x44, 0x55]),
        Err(MediaControlError::InvalidWolMac { .. })
    ));

    // Enrolled device with WoL enabled succeeds on PowerOn with valid approval.
    let mut engine = sample_engine();
    let on_cmd = TvCommand::PowerOn;
    let tok_ok = WriteApprovalToken::for_command("appr-wol-1", "living-room/tv", &on_cmd, 0, 5_000);
    let plan = engine
        .execute("living-room/tv", on_cmd.clone(), Some(&tok_ok), 100)
        .unwrap();
    match plan {
        TvExecutionPlan::WakeOnLan {
            device_id,
            mac: plan_mac,
            packet: plan_pkt,
            ..
        } => {
            assert_eq!(device_id, "living-room/tv");
            assert_eq!(plan_mac, mac);
            assert_eq!(plan_pkt.as_bytes(), &packet);
        }
        other => panic!("expected WakeOnLan, got {other:?}"),
    }

    // Enrolled device with WoL disabled refuses PowerOn.
    let tok_dis =
        WriteApprovalToken::for_command("appr-wol-2", "bedroom/airplay-tv", &on_cmd, 0, 5_000);
    assert_eq!(
        engine
            .execute("bedroom/airplay-tv", on_cmd, Some(&tok_dis), 100)
            .unwrap_err(),
        MediaControlError::WolDisabled {
            device_id: "bedroom/airplay-tv".to_string(),
        }
    );
}

#[test]
fn volume_limit_input_allowlist_and_closed_key_enrollment_are_enforced() {
    let mut engine = sample_engine();

    let loud = TvCommand::SetVolume { level: 80 };
    let tok_loud = WriteApprovalToken::for_command("appr-v", "living-room/tv", &loud, 0, 5_000);
    assert_eq!(
        engine
            .execute("living-room/tv", loud, Some(&tok_loud), 100)
            .unwrap_err(),
        MediaControlError::VolumeExceedsLimit {
            device_id: "living-room/tv".to_string(),
            requested: 80,
            max_volume: 45,
        }
    );

    let bad_input = TvCommand::SetInput {
        input: "HDMI9".to_string(),
    };
    let tok_in = WriteApprovalToken::for_command("appr-i", "living-room/tv", &bad_input, 0, 5_000);
    assert_eq!(
        engine
            .execute("living-room/tv", bad_input, Some(&tok_in), 100)
            .unwrap_err(),
        MediaControlError::InputNotAllowed {
            device_id: "living-room/tv".to_string(),
            input: "HDMI9".to_string(),
        }
    );

    let unenrolled_key = TvCommand::PressKey {
        key: TvRemoteKey::Source,
    };
    let tok_key =
        WriteApprovalToken::for_command("appr-k", "living-room/tv", &unenrolled_key, 0, 5_000);
    assert_eq!(
        engine
            .execute("living-room/tv", unenrolled_key, Some(&tok_key), 100)
            .unwrap_err(),
        MediaControlError::KeyNotEnrolled {
            device_id: "living-room/tv".to_string(),
            key: TvRemoteKey::Source,
        }
    );
}

#[test]
fn feed_session_lifecycle_enforces_ownership_allowlist_and_anti_hijack() {
    let mut engine = sample_engine();

    // Unapproved URIs are refused: file://, javascript:, unapproved host, shell args, traversal.
    let bad_uris = [
        "file:///etc/passwd",
        "javascript:alert(1)",
        "data:text/html,hi",
        "https://evil.example.org/stream.m3u8",
        "https://media.example.test/live.m3u8 --exec id",
        "https://media.example.test/live.m3u8;rm",
        "https://user@media.example.test/live.m3u8",
        "https://media.example.test/../../secret",
        "rtsp://media.example.test/front",
    ];
    for (idx, bad) in bad_uris.iter().enumerate() {
        let cmd = TvCommand::StartFeed {
            uri: (*bad).to_string(),
        };
        let tok = WriteApprovalToken::for_command(
            format!("appr-bad-uri-{idx}"),
            "living-room/tv",
            &cmd,
            0,
            5_000,
        );
        assert!(
            matches!(
                engine.execute("living-room/tv", cmd, Some(&tok), 100),
                Err(MediaControlError::UnapprovedFeedUri { .. })
            ),
            "expected refusal for uri: {bad}"
        );
    }

    // Approved URI starts CastPending -> Playing -> Stopped owned by vulpine.
    let start_cmd = TvCommand::StartFeed {
        uri: "https://media.example.test/cameras/front.m3u8".to_string(),
    };
    let tok_start =
        WriteApprovalToken::for_command("appr-feed-1", "living-room/tv", &start_cmd, 0, 5_000);
    let started = engine
        .execute("living-room/tv", start_cmd, Some(&tok_start), 100)
        .unwrap();
    let session_id = match started {
        TvExecutionPlan::FeedCastStarted { session, .. } => {
            assert_eq!(session.session_owner, VULPINE_SESSION_OWNER);
            assert_eq!(session.state, FeedState::CastPending);
            session.session_id
        }
        other => panic!("expected FeedCastStarted, got {other:?}"),
    };

    let playing = engine.feeds.mark_playing(&session_id, 200).unwrap();
    assert_eq!(playing.state, FeedState::Playing);
    assert_eq!(playing.session_owner, VULPINE_SESSION_OWNER);

    let stop_cmd = TvCommand::StopFeed {
        session_id: session_id.clone(),
    };
    let tok_stop =
        WriteApprovalToken::for_command("appr-feed-2", "living-room/tv", &stop_cmd, 0, 5_000);
    let stopped = engine
        .execute("living-room/tv", stop_cmd, Some(&tok_stop), 300)
        .unwrap();
    match stopped {
        TvExecutionPlan::FeedStopped { session, .. } => {
            assert_eq!(session.state, FeedState::Stopped);
        }
        other => panic!("expected FeedStopped, got {other:?}"),
    }

    // Stopping an already stopped session fails closed.
    let stop_again = TvCommand::StopFeed {
        session_id: session_id.clone(),
    };
    let tok_again =
        WriteApprovalToken::for_command("appr-feed-3", "living-room/tv", &stop_again, 0, 5_000);
    assert_eq!(
        engine
            .execute("living-room/tv", stop_again, Some(&tok_again), 350)
            .unwrap_err(),
        MediaControlError::InvalidFeedTransition {
            session_id,
            from: FeedState::Stopped,
            to: FeedState::Stopped,
        }
    );

    // Foreign session cannot be hijacked or stopped without explicit foreign override approval.
    engine.feeds.register_external_session(
        "ext-99",
        "bedroom/airplay-tv",
        "external-airplay",
        "https://media.example.test/movie.m3u8",
        FeedState::Playing,
        400,
    );
    let hijack_cmd = TvCommand::StartFeed {
        uri: "https://media.example.test/news.m3u8".to_string(),
    };
    let tok_hijack =
        WriteApprovalToken::for_command("appr-hijack", "bedroom/airplay-tv", &hijack_cmd, 0, 5_000);
    assert_eq!(
        engine
            .execute("bedroom/airplay-tv", hijack_cmd, Some(&tok_hijack), 500)
            .unwrap_err(),
        MediaControlError::ForeignSessionActive {
            device_id: "bedroom/airplay-tv".to_string(),
            session_id: "ext-99".to_string(),
            owner: "external-airplay".to_string(),
        }
    );

    let stop_foreign = TvCommand::StopFeed {
        session_id: "ext-99".to_string(),
    };
    let tok_stop_foreign = WriteApprovalToken::for_command(
        "appr-stop-ext",
        "bedroom/airplay-tv",
        &stop_foreign,
        0,
        5_000,
    );
    assert_eq!(
        engine
            .execute(
                "bedroom/airplay-tv",
                stop_foreign.clone(),
                Some(&tok_stop_foreign),
                550
            )
            .unwrap_err(),
        MediaControlError::ForeignSessionOwnership {
            session_id: "ext-99".to_string(),
            owner: "external-airplay".to_string(),
        }
    );

    // Explicit foreign override approval permits stopping the foreign session.
    let mut tok_override = WriteApprovalToken::for_command(
        "appr-stop-ext-ok",
        "bedroom/airplay-tv",
        &stop_foreign,
        0,
        5_000,
    );
    tok_override.allow_foreign_session_override = true;
    let stopped_foreign = engine
        .execute("bedroom/airplay-tv", stop_foreign, Some(&tok_override), 600)
        .unwrap();
    assert!(matches!(
        stopped_foreign,
        TvExecutionPlan::FeedStopped { ref session, .. }
            if session.session_id == "ext-99" && session.state == FeedState::Stopped
    ));
}
