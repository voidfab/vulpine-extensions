//! Standard Webhooks signing: the secret's base64 (binascii's errors) and the HMAC-SHA256.

use super::*;

/// binascii's `a2b_base64` (3.9), after `b64decode(validate=True)`'s alphabet check.
pub(crate) fn a2b_base64(data: &[u8]) -> Result<Vec<u8>, String> {
    let value = |c: u8| -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let (mut quad_pos, mut leftchar, mut pads) = (0u8, 0u8, 0u8);
    for &c in data {
        if c == b'=' {
            if quad_pos >= 2 {
                pads += 1;
                if quad_pos + pads >= 4 {
                    return Ok(out);
                }
            }
            continue;
        }
        let Some(v) = value(c) else { continue };
        pads = 0;
        match quad_pos {
            0 => {
                quad_pos = 1;
                leftchar = v;
            }
            1 => {
                quad_pos = 2;
                out.push((leftchar << 2) | (v >> 4));
                leftchar = v & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((leftchar << 4) | (v >> 2));
                leftchar = v & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((leftchar << 6) | v);
                leftchar = 0;
            }
        }
    }
    match quad_pos {
        0 => Ok(out),
        1 => Err(format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            out.len() / 3 * 4 + 1
        )),
        _ => Err("Incorrect padding".to_string()),
    }
}

/// `base64.b64decode(s, validate=True)` of a str.
pub(crate) fn b64decode_validate(s: &[u32]) -> Result<Vec<u8>, PyErr> {
    if s.iter().any(|&c| c >= 0x80) {
        return Err(value_error(
            "string argument should contain only ASCII characters",
        ));
    }
    let bytes: Vec<u8> = s.iter().map(|&c| c as u8).collect();
    let body_end = bytes
        .iter()
        .position(|&b| !(b.is_ascii_alphanumeric() || b == b'+' || b == b'/'))
        .unwrap_or(bytes.len());
    let tail = &bytes[body_end..];
    if tail.len() > 2 || tail.iter().any(|&b| b != b'=') {
        return Err(PyErr::in_module(
            "binascii",
            "Error",
            "Non-base64 digit found",
        ));
    }
    a2b_base64(&bytes).map_err(|m| PyErr::in_module("binascii", "Error", m))
}

pub fn key_bytes(secret: &[u32]) -> Result<Vec<u8>, PyErr> {
    let mut encoded = py_strip_cp(secret);
    let prefix = str_of(SECRET_PREFIX);
    if encoded.starts_with(&prefix) {
        encoded = &encoded[prefix.len()..];
    }
    // `except (binascii.Error, ValueError)`: any decode failure is the one closed message.
    let key = b64decode_validate(encoded)
        .map_err(|_not_base64| value_error("invalid base64 webhook secret"))?;
    if key.len() < 16 {
        return Err(value_error("the secret decodes to fewer than 16 bytes"));
    }
    Ok(key)
}

pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// `v1,<base64 HMAC-SHA256 of "<id>.<timestamp>.<body>">`.
pub fn sign(secret: &[u32], msg_id: &[u32], timestamp: i64, body: &[u8]) -> Result<String, PyErr> {
    let mut message = encode_utf8(msg_id);
    message.extend_from_slice(format!(".{timestamp}.").as_bytes());
    message.extend_from_slice(body);
    let code = hmac_sha256(&key_bytes(secret)?, &message);
    Ok(format!("v1,{}", net::b64(&code)))
}

/// `str.encode()` (a lone surrogate never reaches here: ids are ASCII).
pub(crate) fn encode_utf8(s: &[u32]) -> Vec<u8> {
    pyjson::lossy(s).into_bytes()
}
