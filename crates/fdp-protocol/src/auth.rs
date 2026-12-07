use rand::RngCore;

/// Domain separation prefix for FDP v1 BLAKE3 challenge-response authentication.
const AUTH_CONTEXT: &str = "FerrumDesk FDP v1 auth token challenge-response";

/// Generate a cryptographically secure 32-byte challenge nonce.
pub fn generate_nonce() -> [u8; 32] {
    let mut nonce = [0u8; 32];
    rand::rng().fill_bytes(&mut nonce);
    nonce
}

/// Derive a 32-byte key from a user-supplied secret token and compute the BLAKE3 keyed MAC
/// over the challenge nonce.
pub fn compute_auth_mac(token: &str, nonce: &[u8; 32]) -> [u8; 32] {
    let key = blake3::derive_key(AUTH_CONTEXT, token.as_bytes());
    let mut hasher = blake3::Hasher::new_keyed(&key);
    hasher.update(b"fdp1-nonce:");
    hasher.update(nonce);
    *hasher.finalize().as_bytes()
}

/// Constant-time verification of a client's authentication MAC.
pub fn verify_auth_mac(token: &str, nonce: &[u8; 32], candidate_mac: &[u8; 32]) -> bool {
    let expected = compute_auth_mac(token, nonce);
    let mut diff = 0u8;
    for (a, b) in expected.iter().zip(candidate_mac.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_response_roundtrip() {
        let nonce = generate_nonce();
        let mac = compute_auth_mac("s3cr3t-token", &nonce);
        assert!(verify_auth_mac("s3cr3t-token", &nonce, &mac));
        assert!(!verify_auth_mac("wrong-token", &nonce, &mac));

        let mut tampered = mac;
        tampered[0] ^= 0x01;
        assert!(!verify_auth_mac("s3cr3t-token", &nonce, &tampered));
    }
}
