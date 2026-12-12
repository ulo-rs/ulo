//! `Secret<T>` is read from serde's value deserializers, which hand the visitor the bare value
//! where a format's deserializer answers a newtype struct.
#![cfg(feature = "serde")]

use std::collections::BTreeMap;

use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde::de::value::{BorrowedStrDeserializer, BytesDeserializer, Error, MapDeserializer, SeqDeserializer, StrDeserializer, U16Deserializer};
use serde::de::{Deserializer, Visitor};
use ulo::Secret;

#[test]
fn a_string_secret_reads_from_a_str_value_deserializer() {
    let value: StrDeserializer<'_, Error> = "hunter22".into_deserializer();
    let secret = Secret::<String>::deserialize(value).unwrap();
    assert_eq!(secret.expose(), "hunter22");
}

#[test]
fn a_number_secret_reads_from_a_number_value_deserializer() {
    let value: U16Deserializer<Error> = 5432u16.into_deserializer();
    assert_eq!(*Secret::<u16>::deserialize(value).unwrap().expose(), 5432);
}

#[test]
fn a_secret_reads_a_sequence_and_a_map_value() {
    let seq: SeqDeserializer<std::vec::IntoIter<u8>, Error> = vec![1u8, 2, 3].into_deserializer();
    assert_eq!(Secret::<Vec<u8>>::deserialize(seq).unwrap().expose(), &[1, 2, 3]);

    let map: MapDeserializer<'_, std::collections::btree_map::IntoIter<String, String>, Error> =
        BTreeMap::from([("k".to_owned(), "v".to_owned())]).into_deserializer();
    let secret = Secret::<BTreeMap<String, String>>::deserialize(map).unwrap();
    assert_eq!(secret.expose().get("k").map(String::as_str), Some("v"));
}

#[test]
fn a_value_of_the_wrong_type_is_the_inner_types_error() {
    let value: StrDeserializer<'_, Error> = "not a number".into_deserializer();
    let error = Secret::<u16>::deserialize(value).unwrap_err().to_string();
    assert!(error.contains("expected u16"), "{error}");
}

#[test]
fn a_borrowed_str_secret_reads_from_a_borrowed_str_value_deserializer() {
    let text = String::from("hunter22");
    let secret = Secret::<&str>::deserialize(BorrowedStrDeserializer::<Error>::new(&text)).unwrap();
    assert_eq!(*secret.expose(), "hunter22");
}

/// A key held as raw bytes, read through `deserialize_bytes` as a format with a bytes type
/// answers it.
#[derive(Debug, PartialEq)]
struct RawKey(Vec<u8>);

impl<'de> Deserialize<'de> for RawKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Raw;
        impl Visitor<'_> for Raw {
            type Value = RawKey;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("bytes")
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<RawKey, E> {
                Ok(RawKey(v.to_vec()))
            }
        }
        deserializer.deserialize_bytes(Raw)
    }
}

#[test]
fn a_bytes_secret_reads_from_a_bytes_value_deserializer() {
    let secret = Secret::<RawKey>::deserialize(BytesDeserializer::<Error>::new(b"k3y")).unwrap();
    assert_eq!(secret.expose(), &RawKey(b"k3y".to_vec()));
}
