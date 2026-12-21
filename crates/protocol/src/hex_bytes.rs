use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use thiserror::Error;

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct HexBytes(pub Vec<u8>);

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum HexDecodeError {
    #[error("empty hex token after prefix '{prefix}'")]
    EmptyToken { prefix: String },
    #[error("odd number of hex digits in token '{token}'")]
    OddLength { token: String },
    #[error("invalid hex character '{ch}' in token '{token}'")]
    InvalidChar { ch: char, token: String },
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub fn decode_hex(input: &str) -> Result<Vec<u8>, HexDecodeError> {
    let mut out = Vec::new();
    for token in input.split_whitespace() {
        let (prefix, digits) = if let Some(rest) = token.strip_prefix("0x") {
            ("0x", rest)
        } else if let Some(rest) = token.strip_prefix("0X") {
            ("0X", rest)
        } else {
            ("", token)
        };

        if digits.is_empty() {
            return Err(HexDecodeError::EmptyToken {
                prefix: prefix.to_owned(),
            });
        }

        if let Some(ch) = digits.chars().find(|c| !c.is_ascii_hexdigit()) {
            return Err(HexDecodeError::InvalidChar {
                ch,
                token: token.to_owned(),
            });
        }

        if !digits.len().is_multiple_of(2) {
            return Err(HexDecodeError::OddLength {
                token: token.to_owned(),
            });
        }

        let raw = digits.as_bytes();
        out.reserve(raw.len() / 2);
        for pair in raw.as_chunks::<2>().0 {
            let hi = hex_nibble(pair[0]).expect("validated ascii hex digit");
            let lo = hex_nibble(pair[1]).expect("validated ascii hex digit");
            out.push((hi << 4) | lo);
        }
    }
    Ok(out)
}

impl HexBytes {
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl Deref for HexBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<[u8]> for HexBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for HexBytes {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

impl From<&[u8]> for HexBytes {
    fn from(value: &[u8]) -> Self {
        Self(value.to_vec())
    }
}

impl fmt::Display for HexBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&encode_hex(&self.0))
    }
}

impl FromStr for HexBytes {
    type Err = HexDecodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        decode_hex(s).map(Self)
    }
}

impl Serialize for HexBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&encode_hex(&self.0))
    }
}

impl<'de> Deserialize<'de> for HexBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HexVisitor;

        impl de::Visitor<'_> for HexVisitor {
            type Value = HexBytes;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a hex-encoded byte string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                decode_hex(value).map(HexBytes).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_str(HexVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_lowercase_compact_hex() {
        let value = HexBytes(vec![0x09, 0x02, 0xAB, 0x00, 0xEF]);
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "\"0902ab00ef\"");
    }

    #[test]
    fn deserializes_empty_and_whitespace_as_empty_vec() {
        assert_eq!(
            serde_json::from_str::<HexBytes>("\"\"").unwrap().0,
            Vec::<u8>::new()
        );
        assert_eq!(
            serde_json::from_str::<HexBytes>("\"  \\t\\n \"").unwrap().0,
            Vec::<u8>::new()
        );
    }

    #[test]
    fn deserializes_compact_spaced_uppercase_and_prefixed_tokens() {
        let expected = vec![0x09, 0x02, 0xAB, 0xCD, 0xEF];
        assert_eq!(
            serde_json::from_str::<HexBytes>("\"0902abcdef\"").unwrap().0,
            expected
        );
        assert_eq!(
            serde_json::from_str::<HexBytes>("\"09 02 AB cd\\tEF\"")
                .unwrap()
                .0,
            expected
        );
        assert_eq!(
            serde_json::from_str::<HexBytes>("\"0x09 0X02 0xABCD ef\"")
                .unwrap()
                .0,
            expected
        );
    }

    #[test]
    fn rejects_bare_prefix() {
        assert!(serde_json::from_str::<HexBytes>("\"0x\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"0X\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"00 0x\"").is_err());
    }

    #[test]
    fn rejects_double_prefix() {
        assert!(serde_json::from_str::<HexBytes>("\"0x0x01\"").is_err());
    }

    #[test]
    fn rejects_colon_separator_and_non_hex() {
        assert!(serde_json::from_str::<HexBytes>("\"01:02\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"01-02\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"zz\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"0é\"").is_err());
    }

    #[test]
    fn rejects_odd_nibbles_per_token() {
        assert!(serde_json::from_str::<HexBytes>("\"0x1\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"1 2\"").is_err());
        assert!(serde_json::from_str::<HexBytes>("\"00 abc\"").is_err());
    }
}
