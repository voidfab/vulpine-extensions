use super::*;
use vulpine_helper_support::best_effort;

const NONCE: &str = "00112233445566778899aabbccddeeff";
const EXP: u64 = 1_791_244_830;
const NOW: u64 = EXP - 20;

fn key() -> Vec<u8> {
    (0u8..32).collect()
}

fn unlock() -> Bound<'static> {
    Bound {
        subject: "front-door/lock",
        verb: "unlock",
        value: "",
        room: "",
        query: "",
    }
}

/// A scratch folder for spent markers, removed by the caller.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vulpine-proof-{name}-{}", std::process::id()));
    best_effort::remove_dir_all(&dir);
    dir
}

/// The vector the gateway's minter (vulpine-voice-gateway `home_actions::confirm_proof`) is held to as well;
/// computed independently with Python's `hmac` module.
#[test]
fn the_shared_vectors_hold() {
    assert_eq!(
        mint(&key(), &unlock(), NONCE, EXP),
        "vp1.00112233445566778899aabbccddeeff.1791244830.eb6962a1bd8f8b60638fe7dc19d2b6bb7dfd03ba6584c9b58ecebedf09d0f7d6"
    );
    let lamp = Bound {
        subject: "office/lamp",
        verb: "brightness",
        value: "30",
        room: "office",
        query: "",
    };
    assert_eq!(
        mint(&key(), &lamp, NONCE, EXP),
        "vp1.00112233445566778899aabbccddeeff.1791244830.7202ccbb83d23c694f527e939c634f7824b4387f8bc9ca1c3d9b23f2a4a1cce5"
    );
}

/// Not any non-blank code with `--confirmed` unlocks.
#[test]
fn a_hand_made_code_is_refused() {
    for code in [
        "4711",
        "  ",
        "vp1.x.y.z",
        "vp1.00112233445566778899aabbccddeeff.1791244830.00",
    ] {
        let got = verify(Some(code), &unlock(), Some(&key()), NOW, None);
        assert!(got.is_err(), "{code:?} verified");
    }
    assert_eq!(
        verify(None, &unlock(), Some(&key()), NOW, None),
        Err(Unverified::Missing)
    );
    assert_eq!(
        verify(Some("4711"), &unlock(), Some(&key()), NOW, None),
        Err(Unverified::Malformed)
    );
}

#[test]
fn a_proof_under_another_key_or_for_another_act_is_refused() {
    let other: Vec<u8> = (1u8..33).collect();
    let forged = mint(&other, &unlock(), NONCE, EXP);
    assert_eq!(
        verify(Some(&forged), &unlock(), Some(&key()), NOW, None),
        Err(Unverified::Mismatch)
    );
    let lock = Bound {
        verb: "lock",
        ..unlock()
    };
    let proof = mint(&key(), &lock, NONCE, EXP);
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), NOW, None),
        Err(Unverified::Mismatch)
    );
    // A real proof is no good without the key on this account.
    let proof = mint(&key(), &unlock(), NONCE, EXP);
    assert_eq!(
        verify(Some(&proof), &unlock(), None, NOW, None),
        Err(Unverified::NoKey)
    );
}

#[test]
fn a_proof_is_good_until_its_expiry_and_never_far_ahead() {
    let proof = mint(&key(), &unlock(), NONCE, EXP);
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), NOW, None),
        Ok(())
    );
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), EXP + 1, None),
        Err(Unverified::Expired)
    );
    let far = mint(&key(), &unlock(), NONCE, NOW + MAX_AHEAD_S + 1);
    assert_eq!(
        verify(Some(&far), &unlock(), Some(&key()), NOW, None),
        Err(Unverified::Expired)
    );
}

#[test]
fn a_proof_is_spent_once() {
    let dir = scratch("spent");
    let proof = mint(&key(), &unlock(), NONCE, EXP);
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), NOW, Some(&dir)),
        Ok(())
    );
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), NOW, Some(&dir)),
        Err(Unverified::Replayed)
    );
    // A forged code never burns a real nonce: the mismatch is found before the spend.
    let dir2 = scratch("forged");
    let forged = mint(&[7u8; 32], &unlock(), NONCE, EXP);
    assert_eq!(
        verify(Some(&forged), &unlock(), Some(&key()), NOW, Some(&dir2)),
        Err(Unverified::Mismatch)
    );
    assert_eq!(
        verify(Some(&proof), &unlock(), Some(&key()), NOW, Some(&dir2)),
        Ok(())
    );
    best_effort::remove_dir_all(&dir);
    best_effort::remove_dir_all(&dir2);
}

#[test]
fn only_an_owner_only_key_file_is_read() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("key");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(KEY_FILE);
    std::fs::write(&path, format!("{}\n", hex(&key()))).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        load_key(&path),
        None,
        "a group- or world-readable key is no key"
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(load_key(&path), Some(key()));
    std::fs::write(&path, "short").unwrap();
    assert_eq!(load_key(&path), None);
    best_effort::remove_dir_all(&dir);
}

#[test]
fn symlink_or_oversized_key_and_symlink_spent_dir_are_refused() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = scratch("symlink-key");
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join("real.key");
    std::fs::write(&real, format!("{}\n", hex(&key()))).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.join(KEY_FILE);
    symlink(&real, &link).unwrap();
    assert_eq!(load_key(&link), None);
    let huge = dir.join("huge.key");
    std::fs::write(&huge, format!("{}{}\n", " ".repeat(2048), hex(&key()))).unwrap();
    std::fs::set_permissions(&huge, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(load_key(&huge), None);
    let real_spent = dir.join("real-spent");
    std::fs::create_dir_all(&real_spent).unwrap();
    let link_spent = dir.join("spent-link");
    symlink(&real_spent, &link_spent).unwrap();
    let proof = mint(&key(), &unlock(), NONCE, EXP);
    assert_eq!(
        verify(
            Some(&proof),
            &unlock(),
            Some(&key()),
            NOW,
            Some(&link_spent)
        ),
        Err(Unverified::NoKey)
    );
    best_effort::remove_dir_all(&dir);
}
