use super::*;

#[test]
fn duplicate_number_across_frigate_and_ring_is_flagged() {
    let map = from_json(
        r#"{
            "frigate": {
                "cameras": {
                    "tiny_c120": {"subject": "camera-2", "room": "living-room", "place": "living room"}
                }
            },
            "ring": {
                "cameras": {
                    "0123456789ab": {"subject": "front-door", "number": 2, "place": "front door"}
                }
            }
        }"#,
    )
    .unwrap();
    assert!(map.has_duplicates());
    assert_eq!(map.duplicate_number_values(), vec![2]);
    assert_eq!(map.duplicate_numbers.len(), 1);
    assert_eq!(map.duplicate_numbers[0].cameras.len(), 2);
    assert_eq!(map.cameras.len(), 2);
    assert!(map
        .cameras
        .iter()
        .all(|c| c.number == Some(2) && c.duplicate_number));
}

#[test]
fn duplicate_within_same_source_and_unique_shared_numbers() {
    let dup = from_json(
        r#"{
            "frigate": {
                "cameras": {
                    "cam_a": {"subject": "camera-1", "number": 2},
                    "cam_b": {"subject": "camera-3", "number": 2}
                }
            }
        }"#,
    )
    .unwrap();
    assert!(dup.has_duplicates());
    assert_eq!(dup.duplicate_number_values(), vec![2]);

    let unique = from_json(
        r#"{
            "frigate": {
                "cameras": {
                    "acme_1": {"subject": "camera-1", "place": "backyard"},
                    "tiny_c120": {"subject": "camera-2", "place": "living room"}
                }
            },
            "ring": {
                "cameras": {
                    "0123456789ab": {"subject": "front-door", "number": 6, "place": "front door"},
                    "abcdef012345": {"subject": "camera-7", "place": "side gate"}
                }
            }
        }"#,
    )
    .unwrap();
    assert!(!unique.has_duplicates());
    assert_eq!(unique.cameras.len(), 4);
    let nums: Vec<Option<u32>> = unique.cameras.iter().map(|c| c.number).collect();
    assert_eq!(nums, vec![Some(1), Some(2), Some(6), Some(7)]);
    assert!(unique.cameras.iter().all(|c| !c.duplicate_number));
}

#[test]
fn old_maps_and_disabled_ring_parse_cleanly() {
    let old = from_json(
        r#"{
            "frigate": {
                "cameras": {
                    "acme_1": {"subject": "backyard-cam", "room": "backyard"}
                }
            },
            "ring": {
                "enabled": false,
                "cameras": {
                    "0123456789ab": {"subject": "front-door", "number": 2}
                }
            }
        }"#,
    )
    .unwrap();
    assert!(!old.has_duplicates());
    assert_eq!(old.cameras.len(), 1);
    assert_eq!(old.cameras[0].number, None);

    let invalid = from_json(
        r#"{
            "frigate": {
                "cameras": {
                    "a": {"subject": "camera-4", "number": 1000},
                    "b": {"subject": "camera-0"}
                }
            }
        }"#,
    )
    .unwrap();
    assert!(!invalid.has_duplicates());
    assert!(invalid.cameras.iter().all(|c| c.number.is_none()));
}
