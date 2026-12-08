//! Random names for the tests: a fresh database, a scratch directory.
//!
//! Compiled only for tests. The controller itself draws no random numbers here.

use ring::rand::{SecureRandom, SystemRandom};

/// `bytes` random bytes from the operating system, as lowercase hex (so twice as many characters).
pub fn random_hex(bytes: usize) -> Result<String, ring::error::Unspecified> {
    let mut buffer = vec![0u8; bytes];
    SystemRandom::new().fill(&mut buffer)?;
    Ok(hex(&buffer))
}

/// `bytes` as lowercase hex.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_is_lowercase_two_digits_per_byte() {
        // Known answer: not produced by `hex` itself.
        assert_eq!(hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(hex(&[]), "");
    }

    #[test]
    fn random_names_have_the_length_asked_for_and_differ() {
        let first = random_hex(6).expect("random");
        let second = random_hex(6).expect("random");
        assert_eq!(first.len(), 12);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second, "two draws of 48 bits collided");
    }
}
