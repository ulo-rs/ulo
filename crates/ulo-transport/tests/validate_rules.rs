//! What `#[derive(Validate)]` does with an optional field and with serde's `rename_all`.

#![allow(non_snake_case)]

use ulo_transport::{FieldViolation, Validate};

#[derive(Validate)]
struct Profile {
    #[validate(length(min = 3, max = 5))]
    nick: Option<String>,
    #[validate(length(min = 2))]
    tags: Option<Vec<u8>>,
    #[validate(email)]
    contact: Option<String>,
}

fn profile(nick: Option<&str>, tags: Option<Vec<u8>>, contact: Option<&str>) -> Profile {
    Profile { nick: nick.map(str::to_owned), tags, contact: contact.map(str::to_owned) }
}

/// An absent optional field passes every rule: it has no length and no address to check.
#[test]
fn an_absent_optional_field_passes() {
    assert_eq!(profile(None, None, None).validate(), Ok(()));
}

/// A present optional text is measured in characters, not as an option of one item.
#[test]
fn a_present_optional_text_is_measured_in_characters() {
    assert_eq!(profile(Some("abcd"), Some(vec![1, 2]), Some("a@b.io")).validate(), Ok(()));
    assert_eq!(
        profile(Some("ab"), Some(vec![1, 2]), None).validate().unwrap_err(),
        [FieldViolation::new("nick", "length must be between 3 and 5")]
    );
    assert_eq!(
        profile(Some("abcdef"), Some(vec![1, 2]), None).validate().unwrap_err(),
        [FieldViolation::new("nick", "length must be between 3 and 5")]
    );
    // Five characters in ten bytes.
    assert_eq!(profile(Some("ééééé"), None, None).validate(), Ok(()));
}

/// A present optional collection is counted in items.
#[test]
fn a_present_optional_collection_is_counted_in_items() {
    assert_eq!(
        profile(None, Some(vec![1]), None).validate().unwrap_err(),
        [FieldViolation::new("tags", "length must be at least 2")]
    );
}

/// `email` on an optional text checks a present value and passes an absent one.
#[test]
fn email_on_an_optional_text_checks_a_present_value() {
    assert_eq!(
        profile(None, None, Some("not an address")).validate().unwrap_err(),
        [FieldViolation::new("contact", "must be an email address")]
    );
    assert_eq!(profile(None, None, Some("ada@example.com")).validate(), Ok(()));
}

/// A field whose value can be absent, `None`, or `null`, `Some(None)`.
#[derive(Validate)]
struct Patch {
    #[validate(length(min = 3))]
    nick: Option<Option<String>>,
    #[validate(length(min = 2))]
    tags: Option<Option<Vec<u8>>>,
    #[validate(email)]
    contact: Option<Option<String>>,
}

/// Each layer of `None` passes, and a present value is measured as one under a single `Option` is.
#[test]
fn a_nested_optional_field_is_checked_at_its_value() {
    for absent in [None, Some(None)] {
        assert_eq!(Patch { nick: absent.clone(), tags: None, contact: absent }.validate(), Ok(()));
    }
    let present = Patch { nick: Some(Some("abcd".into())), tags: Some(Some(vec![1, 2])), contact: Some(Some("ada@example.com".into())) };
    assert_eq!(present.validate(), Ok(()));
    let short = Patch { nick: Some(Some("ab".into())), tags: Some(Some(vec![1])), contact: Some(Some("nope".into())) };
    assert_eq!(
        short.validate().unwrap_err(),
        [
            FieldViolation::new("nick", "length must be at least 3"),
            FieldViolation::new("tags", "length must be at least 2"),
            FieldViolation::new("contact", "must be an email address"),
        ]
    );
}

/// Text that is also a collection of items, as `length` reads it: counted in characters.
struct Both(String, Vec<u8>);

impl AsRef<str> for Both {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl<'a> IntoIterator for &'a Both {
    type Item = &'a u8;
    type IntoIter = std::slice::Iter<'a, u8>;

    fn into_iter(self) -> Self::IntoIter {
        self.1.iter()
    }
}

#[derive(Validate)]
struct Labels {
    #[validate(length(min = 3))]
    plain: Both,
    #[validate(length(min = 3))]
    optional: Option<Both>,
}

/// A type that is both text and a collection is counted in characters, under an `Option` too.
#[test]
fn text_that_is_also_a_collection_is_counted_in_characters() {
    let labels = Labels { plain: Both("abc".into(), vec![1]), optional: Some(Both("abc".into(), vec![1])) };
    assert_eq!(labels.validate(), Ok(()));
}

#[derive(Validate, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
struct Lower {
    #[validate(range(min = 1))]
    UserId: u8,
}

#[derive(Validate, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
struct Snake {
    #[validate(range(min = 1))]
    user_id: u8,
}

/// A violation names the field as serde reads it: under `lowercase` and `snake_case` serde keeps a
/// field name as written, `UserId` included.
#[test]
fn rename_all_lowercase_and_snake_case_keep_the_name_serde_reads() {
    assert_eq!(serde_json::from_str::<Lower>(r#"{"UserId":1}"#).map(|lower| lower.UserId).ok(), Some(1));
    assert_eq!(Lower { UserId: 0 }.validate().unwrap_err(), [FieldViolation::new("UserId", "must be at least 1")]);
    assert_eq!(Snake { user_id: 0 }.validate().unwrap_err(), [FieldViolation::new("user_id", "must be at least 1")]);
}
