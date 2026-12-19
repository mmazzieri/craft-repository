//! The recovery key: 256 random bits, shown once as 54 characters in groups of six, to print or write down. The last
//! two characters check the others, so a typing mistake is told apart from a wrong key.

use std::fmt;

use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{Error, random};

/// Digits without I, L, O and U, so that what is written by hand reads back the same.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const KEY_CHARS: usize = 52;
const CHARS: usize = KEY_CHARS + 2;

pub struct RecoveryKey(Zeroizing<[u8; 32]>);

fn check(bytes: &[u8; 32]) -> [u8; 2] {
    let digest = Sha256::new().chain_update(b"craft-repository recovery check").chain_update(bytes).finalize();
    let bits = u16::from_be_bytes([digest[0], digest[1]]) >> 6;
    [u8::try_from(bits >> 5).unwrap_or(0), u8::try_from(bits & 31).unwrap_or(0)]
}

fn value(c: char) -> Option<u8> {
    let c = match c.to_ascii_uppercase() {
        'O' => '0',
        'I' | 'L' => '1',
        c => c,
    };
    ALPHABET.iter().position(|&a| char::from(a) == c).and_then(|p| u8::try_from(p).ok())
}

impl RecoveryKey {
    pub(crate) fn generate() -> Result<Self, Error> {
        Ok(Self(Zeroizing::new(random()?)))
    }

    pub(crate) fn secret(&self) -> &[u8] {
        self.0.as_ref()
    }

    /// Reads a recovery key as the user types it: case, dashes and spaces do not matter, nor O for 0 or I and L for 1.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let digits: Vec<u8> = text
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(value)
            .collect::<Option<_>>()
            .ok_or(Error::BadRecoveryKey)?;
        if digits.len() != CHARS {
            return Err(Error::BadRecoveryKey);
        }
        let mut bytes = [0u8; 32];
        let (mut acc, mut bits, mut n) = (0u32, 0u32, 0usize);
        for &d in &digits[..KEY_CHARS] {
            acc = (acc << 5) | u32::from(d);
            bits += 5;
            if bits >= 8 {
                bits -= 8;
                if let Some(slot) = bytes.get_mut(n) {
                    *slot = u8::try_from((acc >> bits) & 0xff).unwrap_or(0);
                }
                n += 1;
            }
        }
        // The four bits left over are padding, written as zero.
        if acc & ((1 << bits) - 1) != 0 || check(&bytes) != [digits[KEY_CHARS], digits[KEY_CHARS + 1]] {
            return Err(Error::BadRecoveryKey);
        }
        Ok(Self(Zeroizing::new(bytes)))
    }
}

impl fmt::Display for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut digits = Vec::with_capacity(CHARS);
        let (mut acc, mut bits) = (0u32, 0u32);
        for &b in self.0.iter() {
            acc = (acc << 8) | u32::from(b);
            bits += 8;
            while bits >= 5 {
                bits -= 5;
                digits.push((acc >> bits) & 31);
            }
        }
        digits.push((acc << (5 - bits)) & 31);
        digits.extend(check(&self.0).map(u32::from));
        for (i, d) in digits.iter().enumerate() {
            if i > 0 && i % 6 == 0 {
                f.write_str("-")?;
            }
            let c = usize::try_from(*d).ok().and_then(|d| ALPHABET.get(d)).copied().unwrap_or(b'0');
            write!(f, "{}", char::from(c))?;
        }
        Ok(())
    }
}

impl fmt::Debug for RecoveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryKey(…)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recovery_key_reads_back_as_typed_and_catches_typos() {
        let key = RecoveryKey::generate().unwrap();
        let text = key.to_string();
        let back = RecoveryKey::parse(&text.to_lowercase().replace('-', " ")).unwrap();
        assert_eq!(back.secret(), key.secret());
        // One character changed is told apart from a wrong key, almost always (the check has 10 bits).
        let mut caught = 0;
        for i in (0..text.len()).filter(|&i| text.as_bytes()[i] != b'-') {
            let mut typo = text.clone().into_bytes();
            typo[i] = if typo[i] == b'7' { b'8' } else { b'7' };
            if RecoveryKey::parse(&String::from_utf8(typo).unwrap()).is_err() {
                caught += 1;
            }
        }
        assert!(caught >= 50, "only {caught} typos caught");
        assert!(RecoveryKey::parse("short").is_err());
    }
}
