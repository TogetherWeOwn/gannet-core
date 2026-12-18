//! Signed system calls: the billing system, the web server and the operator reach
//! account controls, credits and reconciliation only with an HMAC-SHA256 over the
//! whole request under `SYSTEM_KEY`. Each nonce is accepted once by the account object.

use sha2::{Digest, Sha256};

/// How far a signature's time may sit from the Worker's clock.
pub const WINDOW_MS: i64 = 300_000;
/// The shortest `SYSTEM_KEY` the Worker accepts. Shorter or absent disables `/system`.
pub const MIN_KEY_BYTES: usize = 32;

/// What is signed. The body enters as its SHA-256, so any byte change breaks the signature.
pub fn message(
    method: &str,
    path: &str,
    account: &str,
    at: &str,
    nonce: &str,
    body: &[u8],
) -> String {
    format!(
        "gannet-system-v1\n{method}\n{path}\n{account}\n{at}\n{nonce}\n{}",
        hex(&Sha256::digest(body))
    )
}

/// Constant-time over the expected signature's length.
pub fn verify(key: &[u8], message: &str, signature: &str) -> bool {
    let expected = hex(&hmac_sha256(key, message.as_bytes()));
    let diff = expected
        .bytes()
        .zip(signature.bytes())
        .fold(0, |diff, (a, b)| diff | (a ^ b));
    expected.len() == signature.len() && std::hint::black_box(diff) == 0
}

/// A nonce is 16 to 64 characters of lowercase letters, digits and '-'.
pub fn valid_nonce(nonce: &str) -> bool {
    (16..=64).contains(&nonce.len())
        && nonce
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::{hex, hmac_sha256, message, valid_nonce, verify};

    #[test]
    fn hmac_matches_rfc_4231() {
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        let long_key = [0xaa; 131];
        assert_eq!(
            hex(&hmac_sha256(
                &long_key,
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn any_changed_field_or_signature_fails() {
        let key = [7u8; 32];
        let m = message("POST", "/system/plan", "a", "1", "n", b"{}");
        let good = hex(&hmac_sha256(&key, m.as_bytes()));
        assert!(verify(&key, &m, &good));
        assert!(!verify(
            &key,
            &message("POST", "/system/plan", "b", "1", "n", b"{}"),
            &good
        ));
        assert!(!verify(
            &key,
            &message("POST", "/system/plan", "a", "1", "n", b"{ }"),
            &good
        ));
        assert!(!verify(&key, &m, &good[..63]));
        assert!(!verify(&[8u8; 32], &m, &good));
        assert!(!verify(&key, &m, &good.to_uppercase()));
    }

    #[test]
    fn nonces_are_bounded() {
        assert!(valid_nonce("0123456789abcdef"));
        assert!(!valid_nonce("0123456789abcde"));
        assert!(!valid_nonce("0123456789ABCDEF"));
        assert!(!valid_nonce(&"a".repeat(65)));
    }
}
