use super::*;

fn cameras() -> Value {
    py::loads(&pyjson::str_of(
        r#"{"acme_1": {"subject": "camera-1", "room": "driveway", "place": "the driveway"},
            "inside": {"subject": "den-cam", "announce": false}}"#,
    ))
    .unwrap()
}

#[test]
fn a_frigate_event_becomes_a_camera_event() {
    let payload = br#"{"type": "new", "after": {"id": "e1", "camera": "acme_1", "label": "person",
        "sub_label": ["visitor", 0.9], "top_score": 0.87654, "current_zones": ["driveway"], "has_snapshot": true}}"#;
    let row = frigate_rows("frigate/events", payload, &cameras(), "frigate")
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::dumps(&row, None),
        r#"{"type": "event", "kind": "camera", "source": "frigate", "camera": "acme_1", "phase": "new", "room": "driveway", "place": "the driveway", "subject": "camera-1/events", "state": "person", "label": "person", "zones": ["driveway"], "event_id": "e1", "sub_label": "visitor", "score": 0.877, "has_snapshot": true}"#
    );
    assert!(frigate_rows("frigate/events", b"{", &cameras(), "frigate")
        .unwrap()
        .is_none());
    assert!(frigate_rows("other/topic", b"{}", &cameras(), "frigate")
        .unwrap()
        .is_none());
}

#[test]
fn a_frigate_review_forwards_objects_zones_review_id_and_detections() {
    let payload = br#"{"type": "new", "after": {"id": "r-1", "camera": "acme_1", "severity": "alert",
        "data": {"objects": ["person"], "zones": ["driveway"], "detections": ["1800000000.1-ev1"]}}}"#;
    let row = frigate_rows("frigate/reviews", payload, &cameras(), "frigate")
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::dumps(&row, None),
        r#"{"type": "event", "kind": "camera", "source": "frigate", "camera": "acme_1", "phase": "new", "room": "driveway", "place": "the driveway", "subject": "camera-1/review", "state": "alert", "label": "alert", "objects": ["person"], "zones": ["driveway"], "review_id": "r-1", "detections": ["1800000000.1-ev1"]}"#
    );
}

#[test]
fn frigate_stats_become_a_health_status() {
    let payload = br#"{"detectors": {"ov": {"inference_speed": 12.06}}, "detection_fps": 7.94,
        "service": {"uptime": 30510.7, "version": "0.17.2-abc", "latest_version": "0.18.0"},
        "cameras": {"acme_1": {"camera_fps": 5.08, "detection_fps": 7.8, "skipped_fps": 0}, "nope": {}}}"#;
    let row = frigate_rows("frigate/stats", payload, &cameras(), "frigate")
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::dumps(&row, None),
        r#"{"type": "status", "source": "frigate", "state": "connected", "health": {"detector": "ov", "inference_ms": 12.1, "detection_fps": 7.9, "uptime_s": 30510, "version": "0.17.2", "latest_version": "0.18.0", "cameras": [{"subject": "camera-1", "fps": 5.1, "detection_fps": 7.8, "skipped_fps": 0.0}]}}"#
    );
}

#[test]
fn ring_listens_on_its_whole_prefix_unless_the_watch_is_off() {
    let on = py::loads(&pyjson::str_of(
        r#"{"topic_prefix": "ring", "location": "loc"}"#,
    ))
    .unwrap();
    assert_eq!(ring_subscription(&on).unwrap(), vec!["ring/#".to_string()]);
    let off = py::loads(&pyjson::str_of(r#"{"location": "loc", "watch": false}"#)).unwrap();
    assert_eq!(ring_subscription(&off).unwrap(), ring_topics(&off).unwrap());
}

/// A fake broker that holds only retained ring/ messages tells no
/// traffic (the bridge is silent however much the broker remembers); a live one is told once, then at most once
/// a minute.
#[test]
fn only_live_messages_from_a_fake_broker_are_traffic() {
    let port = crate::mqtt::tests::flagged_broker(
        0,
        vec![
            ("ring/loc/alarm/status".into(), b"online".to_vec(), true),
            (
                "ring/loc/camera/0123456789ab/status".into(),
                b"online".to_vec(),
                true,
            ),
            (
                "ring/loc/camera/0123456789ab/motion/state".into(),
                b"ON".to_vec(),
                false,
            ),
            (
                "ring/loc/camera/0123456789ab/motion/state".into(),
                b"OFF".to_vec(),
                false,
            ),
        ],
    );
    let mut client = Subscriber::connect("127.0.0.1", port, None, None, "home-test").unwrap();
    client.subscribe(&["ring/#".to_string()]).unwrap();
    let mut traffic = Traffic::new("ring");
    let mut told = Vec::new();
    for at in [100.0, 101.0, 102.0, 103.0] {
        let (_, _, retained) = client.next_flagged().unwrap();
        told.extend(
            traffic
                .observe(retained, at)
                .map(|line| crate::dumps(&line, None)),
        );
    }
    assert_eq!(
        told,
        vec![r#"{"type": "traffic", "source": "ring", "at_ms": 102000}"#.to_string()]
    );
    assert!(traffic.observe(false, 102.0 + TRAFFIC_EVERY_S).is_some());
    let mut retained_only = Traffic::new("ring");
    assert!(retained_only.observe(true, 100.0).is_none());
    assert!(retained_only.observe(true, 1_000.0).is_none());
}

#[test]
fn ring_motion_snapshot_produces_only_fresh_unreplayed_opted_in_events() {
    let block = py::loads(&pyjson::str_of(
        r#"{"announce_events": true, "cameras": {"0123456789ab": {"subject": "front", "place": "front yard", "announce": true}}}"#,
    ))
    .unwrap();
    let record = py::loads(&pyjson::str_of(
        r#"{"subject": "front", "event": "motion", "timestamp": 1791244790}"#,
    ))
    .unwrap();
    let mut events = RingAnnouncements::new(&block).unwrap();
    let row = events.event(&record, false, fixed_now()).unwrap().unwrap();
    assert_eq!(row.get("subject"), Some(&s("front/motion")));
    assert_eq!(row.get("camera"), Some(&s("front")));
    assert_eq!(row.get("place"), Some(&s("front yard")));
    assert_eq!(row.get("label"), Some(&s("motion")));
    assert!(events.event(&record, false, fixed_now()).unwrap().is_none());
    let mut events = RingAnnouncements::new(&block).unwrap();
    assert!(events.event(&record, true, fixed_now()).unwrap().is_none());
    assert!(events
        .event(&record, false, fixed_now() + 180.0)
        .unwrap()
        .is_none());
    assert!(events
        .event(&record, false, fixed_now() - 20.0)
        .unwrap()
        .is_none());
    let muted = py::loads(&pyjson::str_of(
        r#"{"announce_events": true, "cameras": {"0123456789ab": {"subject": "front", "announce": false}}}"#,
    ))
    .unwrap();
    assert!(RingAnnouncements::new(&muted)
        .unwrap()
        .event(&record, false, fixed_now())
        .unwrap()
        .is_none());
    let off = py::loads(&pyjson::str_of(
        r#"{"cameras": {"0123456789ab": {"subject": "front", "announce": true}}}"#,
    ))
    .unwrap();
    assert!(RingAnnouncements::new(&off)
        .unwrap()
        .event(&record, false, fixed_now())
        .unwrap()
        .is_none());
}

fn fixed_now() -> f64 {
    1_791_244_800.0
}

#[test]
fn a_ring_ding_frame_is_kept_owner_only() {
    let dir = std::env::temp_dir().join(format!("vh-ring-{}", std::process::id()));
    crate::best_effort::remove_dir_all(&dir);
    let block = py::loads(&pyjson::str_of(&format!(
        r#"{{"frames_dir": "{}", "cameras": {{"0123456789ab": {{"subject": "front-door"}}, "bad": {{"subject": "x"}}}}}}"#,
        dir.display()
    )))
    .unwrap();
    let env = SourceEnv {
        env: Vec::new(),
        home: "/nonexistent".into(),
        mqtt_env_default: String::new(),
        ring_frames_default: String::new(),
    };
    let mut store = RingFrames::new(&block, &env, fixed_now).unwrap();
    let base = "ring/loc/camera/0123456789ab/snapshot";
    let jpeg = [0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    assert!(store
        .handle(&format!("{base}/image"), &jpeg)
        .unwrap()
        .is_none());
    let rec = store
        .handle(
            &format!("{base}/attributes"),
            br#"{"timestamp": 1791244790, "type": "ding"}"#,
        )
        .unwrap()
        .unwrap();
    assert_eq!(rec.get("file"), Some(&s("front-door.jpg")));
    let mut announcer = RingAnnouncements::new(&block).unwrap();
    assert!(
        announcer.event(&rec, false, fixed_now()).unwrap().is_none(),
        "doorbell remains on the HA path"
    );
    let mode = std::fs::metadata(dir.join("front-door.jpg"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    // an interval snapshot is not an event
    store.handle(&format!("{base}/image"), &jpeg).unwrap();
    assert!(store
        .handle(
            &format!("{base}/attributes"),
            br#"{"timestamp": 1, "type": "interval"}"#
        )
        .unwrap()
        .is_none());
    // The refresh's on-demand snapshot is the camera's new frame, and it never announces.
    store
        .handle(&format!("{base}/image"), b"\xFF\xD8\xFF\xE0\x09")
        .unwrap();
    let fresh = store
        .handle(
            &format!("{base}/attributes"),
            br#"{"timestamp": 1791244790, "type": "on-demand"}"#,
        )
        .unwrap()
        .expect("an on-demand snapshot is stored");
    assert_eq!(fresh.get("event"), Some(&s("on-demand")));
    assert!(announcer
        .event(&fresh, false, fixed_now())
        .unwrap()
        .is_none());
    assert_eq!(store.prune(), 0);
    crate::best_effort::remove_dir_all(&dir);
}
