use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Serializes `BTreeMap<u8, V>` keys as decimal strings and deserializes
/// string keys via `str::parse::<u8>()`, rejecting invalid or duplicate parsed
/// keys (such as `"01"` and `"1"`). Required inside internally tagged enums
/// where serde buffers maps through `ContentDeserializer`.
pub fn serialize<S, V>(map: &BTreeMap<u8, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
{
    let mut ser_map = serializer.serialize_map(Some(map.len()))?;
    for (key, value) in map {
        ser_map.serialize_entry(&key.to_string(), value)?;
    }
    ser_map.end()
}

pub fn deserialize<'de, D, V>(deserializer: D) -> Result<BTreeMap<u8, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct U8MapVisitor<V>(PhantomData<V>);

    impl<'de, V> de::Visitor<'de> for U8MapVisitor<V>
    where
        V: Deserialize<'de>,
    {
        type Value = BTreeMap<u8, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a map with decimal u8 string keys")
        }

        fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
        where
            A: de::MapAccess<'de>,
        {
            let mut out = BTreeMap::new();
            while let Some(raw_key) = access.next_key::<String>()? {
                let parsed = raw_key.parse::<u8>().map_err(|err| {
                    de::Error::custom(format!("invalid u8 map key '{raw_key}': {err}"))
                })?;
                if out.contains_key(&parsed) {
                    return Err(de::Error::custom(format!(
                        "duplicate u8 map key {parsed} (from '{raw_key}')"
                    )));
                }
                let value = access.next_value::<V>()?;
                out.insert(parsed, value);
            }
            Ok(out)
        }
    }

    deserializer.deserialize_map(U8MapVisitor(PhantomData))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum TaggedWrapper {
        Sample {
            #[serde(with = "crate::u8_map")]
            entries: BTreeMap<u8, String>,
        },
    }

    #[test]
    fn round_trips_inside_internally_tagged_enum() {
        let mut entries = BTreeMap::new();
        entries.insert(1, "Acme".to_owned());
        entries.insert(42, "Widget".to_owned());
        let original = TaggedWrapper::Sample { entries };

        let json = serde_json::to_string(&original).unwrap();
        let decoded: TaggedWrapper = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, original);
    }

    #[test]
    fn rejects_duplicate_parsed_keys() {
        let json = r#"{"type":"sample","entries":{"01":"a","1":"b"}}"#;
        assert!(serde_json::from_str::<TaggedWrapper>(json).is_err());
    }

    #[test]
    fn rejects_out_of_range_and_non_numeric_keys() {
        for key in ["256", "-1", "", "abc", "0x01"] {
            let json = format!(r#"{{"type":"sample","entries":{{"{key}":"v"}}}}"#);
            assert!(
                serde_json::from_str::<TaggedWrapper>(&json).is_err(),
                "expected key '{key}' to fail"
            );
        }
    }
}
