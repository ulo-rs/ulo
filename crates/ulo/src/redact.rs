//! Redaction. Every error the core did not create itself, from user code, integrations or
//! transports, passes through [`redact`] before it is stored in any core error type, and what is
//! stored is a [`Redacted`]. The scope is the error's origin, not a list of variants.
//!
//! The function replaces every `Secret<_>` registered with the graph and, as a backstop, strips
//! the userinfo from anything shaped like a URL. On the `try_value` path the registry may hold
//! nothing to replace, since the secret can sit inside the configuration that failed to load; the
//! strip is then the only protection, a backstop and not a guarantee.

use std::any::Any;
use std::borrow::Cow;
use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, PoisonError, RwLock, TryLockError};

use crate::timer::BoxError;

/// An error from outside the core, as every core error stores one: the original, and a text with
/// every [`Secret`] the graph registered replaced by `[redacted]` and the userinfo of anything
/// shaped like a URL stripped. The text is the error's message followed by each message down its
/// `source()` chain, a link whose message the text already holds and a `Permanent`'s label
/// skipped, a panic's message for a caught panic, or a text the core wrote for it.
/// Formatting writes that text and never the original; `source()` is `None`, so a reporter walking
/// the chain stops at the text too. The original is reached through
/// [`downcast_ref`](Self::downcast_ref) and [`original`](Self::original) alone, which is what lets
/// an error handler map a constructor's domain error to a status.
///
/// The failure of an execution-scoped build is cached for its execution, and every reader of it
/// receives a `Redacted` sharing one original; both methods reach that original from each of
/// them.
pub struct Redacted {
    parts: Box<Parts>,
}

const _: () = assert!(size_of::<Redacted>() < 128, "clippy's `result_large_err` fires at 128 bytes");

/// One allocation, so an error carrying a `Redacted` holds a pointer.
struct Parts {
    inner: BoxError,
    text: String,
}

impl Redacted {
    /// The original, by type.
    pub fn downcast_ref<E: Error + 'static>(&self) -> Option<&E> {
        self.original().downcast_ref::<E>()
    }

    /// The original, unredacted, for a walk of its own chain, which `source()` stops short of.
    /// Its `Display`, its `Debug` and every link of its `source()` chain print what the redaction
    /// replaced, so a caller writing any of them to a log or a reply prints the secret.
    pub fn original(&self) -> &(dyn Error + 'static) {
        match self.parts.inner.downcast_ref::<SharedOriginal>() {
            Some(shared) => &*shared.0,
            None => &*self.parts.inner,
        }
    }

    pub(crate) fn from_parts(inner: BoxError, text: String) -> Self {
        Redacted { parts: Box::new(Parts { inner, text }) }
    }

    /// The same error with its original behind a shared pointer, so [`share`](Self::share) can
    /// hand a copy to each reader of one cached failure.
    pub(crate) fn into_shared(self) -> Redacted {
        if self.parts.inner.is::<SharedOriginal>() {
            return self;
        }
        let Parts { inner, text } = *self.parts;
        Redacted::from_parts(Box::new(SharedOriginal(Arc::from(inner))), text)
    }

    /// Another handle on this error's original, when [`into_shared`](Self::into_shared) made it
    /// shareable.
    pub(crate) fn share(&self) -> Option<Redacted> {
        let shared = self.parts.inner.downcast_ref::<SharedOriginal>()?;
        Some(Redacted::from_parts(Box::new(SharedOriginal(Arc::clone(&shared.0))), self.parts.text.clone()))
    }
}

/// One original held by every `Redacted` that [`Redacted::share`] handed out. No caller sees it:
/// [`Redacted::original`] answers the error it holds.
struct SharedOriginal(Arc<dyn Error + Send + Sync>);

impl fmt::Display for SharedOriginal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&*self.0, f)
    }
}

impl fmt::Debug for SharedOriginal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl Error for SharedOriginal {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

impl fmt::Display for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.parts.text)
    }
}

impl fmt::Debug for Redacted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.parts.text)
    }
}

impl Error for Redacted {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        None
    }
}

/// A credential that never prints: `Debug` and `Display` write `[redacted]` in place of the value.
///
/// Once registered with the graph, its text is also replaced by `[redacted]` wherever it appears
/// in an error the graph reports, and in the message and details of an error a transport sends
/// to a caller ([`AppHandle::redact_text`](crate::AppHandle::redact_text)). It is registered by
/// `m.secret(&self.url)`, by `#[module]` for each field of a configured module whose type is a
/// `Secret<_>` or an `Option`, `Vec`, `BTreeMap` or `HashMap` of one, or by binding a
/// `Secret<String>` or a `Secret<&'static str>` with `m.value(..)`. A `Secret<_>` inside another
/// type a `#[module]` field holds is not reached, nor is any other `Secret<T>` bound by value; each
/// needs `m.secret(..)`, or its text stays visible in reports.
///
/// A secret shorter than four characters stays registered, and no message is matched against it:
/// a text that short is contained in most messages, and replacing it would mangle them without
/// hiding anything. `ulo-config` applies the same floor to the messages it checks.
///
/// `Debug` and `Display` never print the value, wherever the secret appears, including inside a
/// type that derives `Debug`. Equality and hashing are the value's, so a configured module holding
/// one keeps identity by value. With the `serde` feature, `Secret<T>` implements `Deserialize`,
/// read as `T` whether the deserializer answers a newtype struct or hands over the bare value, as
/// serde's `IntoDeserializer` value deserializers do; it implements no `Serialize`.
///
/// ```
/// use ulo::Secret;
///
/// let secret = Secret::new("hunter2".to_owned());
/// assert_eq!(format!("{secret:?}"), "Secret([redacted])");
/// assert_eq!(format!("{secret}"), "[redacted]");
/// ```
///
/// Under `Debug`, the framework's own types print no value the caller supplied: a request head, a
/// header, a metadata map, a query string, an init payload and a GraphQL variable print their
/// names or keys and no value. The path of a call and a GraphQL document print, since they name the
/// call. An extraction error of the framework's decoders names what did not fit by its path, the
/// kind of value found and what the type expected, and quotes no value under `Display` or `Debug`.
/// A value the server wrote may print, such as a response header or a refusal's
/// `WWW-Authenticate` or `Retry-After`; a `Secret` among them still redacts itself. A body type
/// generic over the application's own `T` prints the application's data, which ulo cannot
/// classify; wrap a credential field in `Secret`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret<T> {
    value: T,
}

impl<T> Secret<T> {
    /// Wraps `value`. Nothing is registered: see the type's documentation for how a secret
    /// reaches the graph.
    pub fn new(value: T) -> Self {
        Secret { value }
    }

    /// The value, for the code that uses the credential. What prints it prints the secret.
    pub fn expose(&self) -> &T {
        &self.value
    }

    /// The value, unwrapped.
    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T: Hash> Hash for Secret<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl<T> fmt::Debug for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([redacted])")
    }
}

impl<T> fmt::Display for Secret<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl From<String> for Secret<String> {
    fn from(value: String) -> Self {
        Secret::new(value)
    }
}

impl From<&str> for Secret<String> {
    fn from(value: &str) -> Self {
        Secret::new(value.to_owned())
    }
}

thread_local! {
    /// The texts of the secrets deserialised on this thread while a collection is open, `None`
    /// outside one. A deserialisation is synchronous, so one thread-local scoped to the call holds
    /// exactly what that call produced.
    static COLLECTOR: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Runs `f` with a collection open on this thread and answers what it collected: the text of
/// every scalar a `Secret`'s inner value was read from. The collection open before, if any, is
/// restored afterwards, also when `f` unwinds, and receives nothing of this one's.
pub(crate) fn collecting<R>(f: impl FnOnce() -> R) -> (R, Vec<String>) {
    struct Restore(Option<Vec<String>>);

    impl Drop for Restore {
        fn drop(&mut self) {
            let previous = self.0.take();
            let _ = COLLECTOR.try_with(|c| *c.borrow_mut() = previous);
        }
    }

    let previous = COLLECTOR.try_with(|c| c.borrow_mut().replace(Vec::new())).ok().flatten();
    let restore = Restore(previous);
    let answer = f();
    let collected = COLLECTOR.try_with(|c| c.borrow_mut().take()).ok().flatten().unwrap_or_default();
    drop(restore);
    (answer, collected)
}

#[cfg(feature = "serde")]
mod serde_impl {
    //! `Secret<T>: Deserialize` and the capture that feeds the collector `collect_secrets` opens.
    //!
    //! The capture wraps the deserializer `T` reads from and records the text of every scalar it
    //! visits, so a `Secret<T>` is collected whatever `T` is, `Display` or not, from every
    //! deserializer that answers `deserialize_newtype_struct` with `visit_newtype_struct`, serde's
    //! buffered content under `flatten` and `untagged` included. A deserializer that hands the
    //! visitor the bare value is not wrapped, and what it hands over is not recorded.
    //! It descends through `Some` and newtypes; it records nothing inside a sequence, a map or an
    //! enum, and nothing under a request for an `Option`, whose flattened form serde answers
    //! through a visitor method that is not public API. A `bool` and a unit are not recorded: as
    //! redaction texts they would replace every `true` in every error.

    use std::fmt;
    use std::marker::PhantomData;

    use serde::de::value::{
        BorrowedBytesDeserializer, BorrowedStrDeserializer, BytesDeserializer, EnumAccessDeserializer, MapAccessDeserializer,
        SeqAccessDeserializer, UnitDeserializer,
    };
    use serde::de::{Deserialize, Deserializer, EnumAccess, Error, IntoDeserializer, MapAccess, SeqAccess, Visitor};

    use super::{COLLECTOR, Secret};

    /// Read as a newtype named `"Secret"`, so `ulo-config`'s deserializer recognises it by that
    /// name and records it with its path and origin. Another deserializer that answers
    /// `deserialize_newtype_struct` with `visit_newtype_struct` reads the inner value as if the
    /// wrapper were absent; one that forwards it to `deserialize_any`, as serde's own
    /// `IntoDeserializer` value deserializers do, hands the visitor the value itself, which the
    /// visitor reads as `T` through serde's value deserializer for the value's type. While
    /// `ulo-config`'s collection is open on the thread, the text of a value read through
    /// `visit_newtype_struct` is also recorded there, which is what registers a secret under
    /// `#[serde(flatten)]` and `#[serde(untagged)]`, where serde buffers the field and the name
    /// never reaches the deserializer. A bare value is read and not recorded.
    ///
    /// The limit: an error `T`'s own `Deserialize` raises through `Error::custom` carries `T`'s
    /// message, and such a message may quote its input. Outside `flatten` and `untagged`,
    /// `ulo-config` renders a problem under a secret's path from the path and the kind alone.
    /// Under them the secret is registered, through the collector, but its path is not known to
    /// be a secret's, so `ulo-config` checks the section's problems afterwards against the text
    /// of every secret the collector held and replaces a message that contains one. That holds
    /// when `T` read its input as a scalar before it failed, which is what put the text in the
    /// collector, and for a secret of four characters or more.
    ///
    /// `Secret` has no `Serialize`: writing one out through serde does not compile.
    impl<'de, T: Deserialize<'de>> Deserialize<'de> for Secret<T> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_newtype_struct("Secret", SecretVisitor(PhantomData))
        }
    }

    struct SecretVisitor<T>(PhantomData<fn() -> T>);

    macro_rules! via_value {
        ($($method:ident: $ty:ty),* $(,)?) => {$(
            fn $method<E: Error>(self, v: $ty) -> Result<Secret<T>, E> {
                T::deserialize(IntoDeserializer::<'de, E>::into_deserializer(v)).map(Secret::new)
            }
        )*};
    }

    impl<'de, T: Deserialize<'de>> Visitor<'de> for SecretVisitor<T> {
        type Value = Secret<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a secret value")
        }

        fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Secret<T>, D::Error> {
            let value = if collection_open() { T::deserialize(Capture(deserializer))? } else { T::deserialize(deserializer)? };
            Ok(Secret::new(value))
        }

        // A deserializer that forwards `deserialize_newtype_struct` to `deserialize_any`, serde's
        // value deserializers among them, hands the inner value to the visitor directly. Each
        // value is read as `T` through the value deserializer for its own type.
        via_value!(
            visit_bool: bool,
            visit_i8: i8,
            visit_i16: i16,
            visit_i32: i32,
            visit_i64: i64,
            visit_i128: i128,
            visit_u8: u8,
            visit_u16: u16,
            visit_u32: u32,
            visit_u64: u64,
            visit_u128: u128,
            visit_f32: f32,
            visit_f64: f64,
            visit_char: char,
            visit_str: &str,
            visit_string: String,
        );

        fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Secret<T>, E> {
            T::deserialize(BorrowedStrDeserializer::<E>::new(v)).map(Secret::new)
        }

        fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Secret<T>, E> {
            T::deserialize(BytesDeserializer::<E>::new(v)).map(Secret::new)
        }

        fn visit_borrowed_bytes<E: Error>(self, v: &'de [u8]) -> Result<Secret<T>, E> {
            T::deserialize(BorrowedBytesDeserializer::<E>::new(v)).map(Secret::new)
        }

        fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Secret<T>, E> {
            T::deserialize(BytesDeserializer::<E>::new(&v)).map(Secret::new)
        }

        fn visit_unit<E: Error>(self) -> Result<Secret<T>, E> {
            T::deserialize(UnitDeserializer::<E>::new()).map(Secret::new)
        }

        fn visit_none<E: Error>(self) -> Result<Secret<T>, E> {
            T::deserialize(UnitDeserializer::<E>::new()).map(Secret::new)
        }

        fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Secret<T>, D::Error> {
            T::deserialize(deserializer).map(Secret::new)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Secret<T>, A::Error> {
            T::deserialize(SeqAccessDeserializer::new(seq)).map(Secret::new)
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Secret<T>, A::Error> {
            T::deserialize(MapAccessDeserializer::new(map)).map(Secret::new)
        }

        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Secret<T>, A::Error> {
            T::deserialize(EnumAccessDeserializer::new(data)).map(Secret::new)
        }
    }

    fn collection_open() -> bool {
        COLLECTOR.try_with(|c| c.borrow().is_some()).unwrap_or(false)
    }

    /// An empty text is not recorded, as the registry ignores one.
    fn record(text: String) {
        if text.is_empty() {
            return;
        }
        let _ = COLLECTOR.try_with(|c| {
            if let Some(texts) = c.borrow_mut().as_mut() {
                texts.push(text);
            }
        });
    }

    struct Capture<D>(D);

    macro_rules! forward {
        ($($method:ident),* $(,)?) => {$(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                self.0.$method(Recording(visitor))
            }
        )*};
    }

    impl<'de, D: Deserializer<'de>> Deserializer<'de> for Capture<D> {
        type Error = D::Error;

        forward!(
            deserialize_any,
            deserialize_bool,
            deserialize_i8,
            deserialize_i16,
            deserialize_i32,
            deserialize_i64,
            deserialize_i128,
            deserialize_u8,
            deserialize_u16,
            deserialize_u32,
            deserialize_u64,
            deserialize_u128,
            deserialize_f32,
            deserialize_f64,
            deserialize_char,
            deserialize_str,
            deserialize_string,
            deserialize_bytes,
            deserialize_byte_buf,
            deserialize_unit,
            deserialize_seq,
            deserialize_map,
            deserialize_identifier,
            deserialize_ignored_any,
        );

        /// Unwrapped: see the module's documentation.
        fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            self.0.deserialize_option(visitor)
        }

        fn deserialize_unit_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
            self.0.deserialize_unit_struct(name, Recording(visitor))
        }

        fn deserialize_newtype_struct<V: Visitor<'de>>(self, name: &'static str, visitor: V) -> Result<V::Value, Self::Error> {
            self.0.deserialize_newtype_struct(name, Recording(visitor))
        }

        fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
            self.0.deserialize_tuple(len, Recording(visitor))
        }

        fn deserialize_tuple_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            len: usize,
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.deserialize_tuple_struct(name, len, Recording(visitor))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            name: &'static str,
            fields: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.deserialize_struct(name, fields, Recording(visitor))
        }

        fn deserialize_enum<V: Visitor<'de>>(
            self,
            name: &'static str,
            variants: &'static [&'static str],
            visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0.deserialize_enum(name, variants, Recording(visitor))
        }

        fn is_human_readable(&self) -> bool {
            self.0.is_human_readable()
        }
    }

    struct Recording<V>(V);

    macro_rules! record_display {
        ($($method:ident: $ty:ty),* $(,)?) => {$(
            fn $method<E: Error>(self, v: $ty) -> Result<Self::Value, E> {
                record(v.to_string());
                self.0.$method(v)
            }
        )*};
    }

    impl<'de, V: Visitor<'de>> Visitor<'de> for Recording<V> {
        type Value = V::Value;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.expecting(f)
        }

        record_display!(
            visit_i8: i8,
            visit_i16: i16,
            visit_i32: i32,
            visit_i64: i64,
            visit_i128: i128,
            visit_u8: u8,
            visit_u16: u16,
            visit_u32: u32,
            visit_u64: u64,
            visit_u128: u128,
            visit_f32: f32,
            visit_f64: f64,
            visit_char: char,
        );

        fn visit_bool<E: Error>(self, v: bool) -> Result<Self::Value, E> {
            self.0.visit_bool(v)
        }

        fn visit_str<E: Error>(self, v: &str) -> Result<Self::Value, E> {
            record(v.to_owned());
            self.0.visit_str(v)
        }

        fn visit_borrowed_str<E: Error>(self, v: &'de str) -> Result<Self::Value, E> {
            record(v.to_owned());
            self.0.visit_borrowed_str(v)
        }

        fn visit_string<E: Error>(self, v: String) -> Result<Self::Value, E> {
            record(v.clone());
            self.0.visit_string(v)
        }

        /// Recorded only as UTF-8: the registry replaces text.
        fn visit_bytes<E: Error>(self, v: &[u8]) -> Result<Self::Value, E> {
            record_bytes(v);
            self.0.visit_bytes(v)
        }

        fn visit_borrowed_bytes<E: Error>(self, v: &'de [u8]) -> Result<Self::Value, E> {
            record_bytes(v);
            self.0.visit_borrowed_bytes(v)
        }

        fn visit_byte_buf<E: Error>(self, v: Vec<u8>) -> Result<Self::Value, E> {
            record_bytes(&v);
            self.0.visit_byte_buf(v)
        }

        fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
            self.0.visit_none()
        }

        fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
            self.0.visit_some(Capture(deserializer))
        }

        fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
            self.0.visit_unit()
        }

        fn visit_newtype_struct<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
            self.0.visit_newtype_struct(Capture(deserializer))
        }

        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
            self.0.visit_seq(seq)
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            self.0.visit_map(map)
        }

        fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<Self::Value, A::Error> {
            self.0.visit_enum(data)
        }
    }

    fn record_bytes(v: &[u8]) {
        if let Ok(text) = std::str::from_utf8(v) {
            record(text.to_owned());
        }
    }
}

/// The secrets one graph registered, as the text the redaction function replaces. A graph
/// redacts with its own registry, never the process's ([`with_process_secrets`]), which would
/// leak between tests.
#[derive(Clone, Default)]
pub(crate) struct SecretRegistry {
    pub(crate) texts: Vec<String>,
    /// The indices into `texts` of the secrets of at least [`MIN_MATCHED`] characters, bucketed
    /// by their first byte and longest first within a bucket: a position in the text is tested
    /// only against the secrets starting with its byte. Empty when no secret is that long.
    by_first: Vec<Vec<usize>>,
}

impl SecretRegistry {
    /// An empty text is ignored: it would match between every two characters.
    pub(crate) fn register(&mut self, text: String) {
        if text.is_empty() || self.texts.contains(&text) {
            return;
        }
        if text.chars().count() >= MIN_MATCHED {
            if self.by_first.is_empty() {
                self.by_first = vec![Vec::new(); 256];
            }
            let bucket = &mut self.by_first[usize::from(text.as_bytes()[0])];
            bucket.push(self.texts.len());
            let texts = &self.texts;
            let len = |i: &usize| texts.get(*i).map_or(text.len(), String::len);
            bucket.sort_by_key(|i| std::cmp::Reverse(len(i)));
        }
        self.texts.push(text);
    }

    /// Every registered text of at least [`MIN_MATCHED`] characters replaced by the marker,
    /// longest first, so a secret containing another is replaced whole. One pass over the text, so
    /// a replacement is never matched again by a shorter secret. Borrowed when nothing matched,
    /// and without a scan when no secret is long enough to be matched.
    fn replace<'t>(&self, text: &'t str) -> Cow<'t, str> {
        if self.by_first.is_empty() {
            return Cow::Borrowed(text);
        }
        let bytes = text.as_bytes();
        let mut out: Option<String> = None;
        let mut copied = 0;
        let mut at = 0;
        'scan: while at < bytes.len() {
            for &index in &self.by_first[usize::from(bytes[at])] {
                let secret = &self.texts[index];
                if bytes[at..].starts_with(secret.as_bytes()) {
                    let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
                    out.push_str(&text[copied..at]);
                    out.push_str(MARKER);
                    at += secret.len();
                    copied = at;
                    continue 'scan;
                }
            }
            at += 1;
            while !text.is_char_boundary(at) {
                at += 1;
            }
        }
        match out {
            Some(mut out) => {
                out.push_str(&text[copied..]);
                Cow::Owned(out)
            }
            None => Cow::Borrowed(text),
        }
    }
}

/// The secrets of the graph an app serves, for a value made before the graph exists that redacts
/// on its behalf: the app's runtime, which redacts the panic of a task spawned through it. The app
/// sets it from the graph `wire` built and again from each graph a `load` publishes.
#[derive(Clone, Default)]
pub(crate) struct Redactor(Arc<RwLock<Arc<SecretRegistry>>>);

impl Redactor {
    /// Also records `secrets` for the process's redacting panic hook, which runs outside any app.
    pub(crate) fn set(&self, secrets: &SecretRegistry) {
        record_for_process(&secrets.texts);
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(secrets.clone());
    }

    /// [`redact_panic`] with the secrets set last.
    pub(crate) fn panic(&self, payload: Box<dyn Any + Send>) -> Redacted {
        let secrets = Arc::clone(&*self.0.read().unwrap_or_else(PoisonError::into_inner));
        redact_panic(&secrets, payload)
    }
}

/// Every secret a graph in this process registered, recorded when an app takes the graph at
/// `wire` and at each `load`, and every text `collect_secrets` collected: what the hook
/// `crate::panic::install_redacting_hook` installs replaces, since a panic hook runs on whatever
/// thread panicked, inside no app. Process-wide and never emptied, so a secret of an app since
/// dropped stays replaced. No graph reads it: each redacts with its own registry.
///
/// The hook may run on a thread that panicked anywhere, so the lock is held only to swap the
/// pointer, which cannot panic, and the hook reads it with `try_read` alone (see
/// [`with_process_secrets`]). [`RECORDING`] orders the writers, which build the next registry
/// outside the lock.
static PROCESS: RwLock<Option<Arc<SecretRegistry>>> = RwLock::new(None);

static RECORDING: Mutex<()> = Mutex::new(());

/// How many times [`with_process_secrets`] tries the lock, yielding between tries, before it gives
/// up. A writer holds it for a pointer swap, so a try that fails throughout means a thread stopped
/// inside one.
const READ_ATTEMPTS: usize = 1000;

/// Adds `texts` to the process's registry; a text already there, or empty, is skipped.
pub(crate) fn record_for_process(texts: &[String]) {
    let _recording = RECORDING.lock().unwrap_or_else(PoisonError::into_inner);
    let current = PROCESS.read().unwrap_or_else(PoisonError::into_inner).clone();
    let known = |text: &String| text.is_empty() || current.as_ref().is_some_and(|held| held.texts.contains(text));
    if texts.iter().all(known) {
        return;
    }
    let mut next = current.as_deref().cloned().unwrap_or_default();
    for text in texts {
        next.register(text.clone());
    }
    let next = Some(Arc::new(next));
    let previous = std::mem::replace(&mut *PROCESS.write().unwrap_or_else(PoisonError::into_inner), next);
    // Dropped outside the lock, so nothing but the swap runs under it.
    drop(previous);
}

/// `f` over the process's registry, empty before anything is recorded; `None` when the lock was
/// held by a writer on every one of [`READ_ATTEMPTS`] tries. Never waits on the lock, so a thread
/// that panicked holding it, which the swap never does, could not deadlock here either.
pub(crate) fn with_process_secrets<R>(f: impl FnOnce(&SecretRegistry) -> R) -> Option<R> {
    for _ in 0..READ_ATTEMPTS {
        let held = match PROCESS.try_read() {
            Ok(guard) => guard.clone(),
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner().clone(),
            Err(TryLockError::WouldBlock) => {
                std::thread::yield_now();
                continue;
            }
        };
        let empty = SecretRegistry::default();
        return Some(f(held.as_deref().unwrap_or(&empty)));
    }
    None
}

/// The process registry's write lock, held by the caller, for the test that reads it held.
#[cfg(test)]
pub(crate) fn hold_process_lock_for_test() -> std::sync::RwLockWriteGuard<'static, Option<Arc<SecretRegistry>>> {
    PROCESS.write().unwrap_or_else(PoisonError::into_inner)
}

const MARKER: &str = "[redacted]";

/// The shortest secret, in characters, a message is matched against. A shorter one stays
/// registered; `ulo-config`'s scrub of its own messages uses the same floor.
const MIN_MATCHED: usize = 4;

/// The one function every outside error passes through before a core error type stores it.
///
/// The text is the error's message followed by each message down its `source()` chain, since
/// `Redacted::source()` answers `None` and a reporter can reach no further than the text. A link
/// whose message the text already holds is not repeated.
pub(crate) fn redact(secrets: &SecretRegistry, error: BoxError) -> Redacted {
    let text = scrub(secrets, &chain_text(&*error));
    Redacted::from_parts(error, text)
}

/// An outside error under a text the core wrote for it, such as a [`PrepareError`] written
/// against the whole startup report's names, scrubbed the same way.
///
/// [`PrepareError`]: crate::PrepareError
pub(crate) fn redact_as(secrets: &SecretRegistry, error: BoxError, text: String) -> Redacted {
    Redacted::from_parts(error, scrub(secrets, &text))
}

/// A caught panic payload, converted to a message and redacted the same way.
pub(crate) fn redact_panic(secrets: &SecretRegistry, payload: Box<dyn Any + Send>) -> Redacted {
    let message = panic_text(&*payload);
    let text = scrub(secrets, &message);
    Redacted::from_parts(Box::new(PanicMessage(message)), text)
}

/// A panic payload's message, unredacted: the `&str` or `String` `panic!` carries, and a fixed
/// text for any other payload.
pub(crate) fn panic_text(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "a panic whose payload is not a string".to_owned()
    }
}

/// The backstop: `scheme://user:password@host` becomes `scheme://[redacted]@host`.
///
/// The authority ends where RFC 3986 ends it, at `/`, `?` or `#`, or at whitespace, a quote or
/// an angle bracket around a URL in prose; its last `@` ends the userinfo.
pub(crate) fn strip_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, tail) = rest.split_at(at + "://".len());
        out.push_str(head);
        let end = tail
            .find(|c: char| matches!(c, '/' | '?' | '#' | '"' | '\'' | '`' | '<' | '>') || c.is_whitespace())
            .unwrap_or(tail.len());
        let (authority, after) = tail.split_at(end);
        match authority.rfind('@') {
            Some(i) => {
                out.push_str(MARKER);
                out.push_str(&authority[i..]);
            }
            None => out.push_str(authority),
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `url` as a module setting reports it: its scheme, host, port and path, never its userinfo,
/// query or fragment. `redis://:key@cache:6379/2?protocol=resp3` is
/// `redis://cache:6379/2`, and `redis+unix:///run/redis.sock?pass=key` is
/// `redis+unix:///run/redis.sock`.
///
/// The URL is read as RFC 3986 reads it, and as [`strip_userinfo`] reads the authority: the query
/// starts at the first `?` and the fragment at the first `#`, the authority follows `scheme://`
/// or a leading `//` and ends at `/`, `?` or `#`, and its last `@` ends the userinfo. A value
/// with neither is read from its authority, so `key@cache:6379` is `cache:6379`.
///
/// An unencoded `/`, `?` or `#` inside the userinfo ends the authority there, and what precedes
/// the cut could be read as a host: `redis://token?x@cache` as the host `token`, and
/// `redis://user:12?x@cache` as the host `user` and the port `12`. The rule that keeps such a
/// fragment out is one: when the text kept could precede an `@` of the original, an `@` anywhere
/// after the start of the host, in the path, the query or the fragment, the URL is reported as its
/// scheme and `[unreadable]`, path and all, so two such URLs under one scheme compare equal. A
/// URL whose authority does not read as a host and a port of digits is reported the same way.
/// `http://host?login=me@corp` is `[unreadable]` by that rule too: a reader that does not end the
/// authority at `?` reads `host?login=me` as its userinfo.
///
/// A text with no scheme whose userinfo opens with a scheme token and `://` is read as written:
/// `Q://9@billing:7000` is scheme `Q` and user `9`, and is reported `Q://billing:7000`. Nothing
/// of the userinfo after the scheme position is printed.
pub(crate) fn setting_url(url: &str) -> String {
    report(url, false)
}

/// `list` as a module setting reports a comma-separated list of URLs, a client splitting it at its
/// commas before reading each: each element as [`setting_url`] reports it, joined with `,`. A
/// comma may sit inside a password or a query value, so the text after it may be the rest of the
/// element before it. Three rules keep a secret's tail out of the report:
///
/// - An element holding no `@` is `[unreadable]` when any later element holds one, whether or not
///   that later element opens with a scheme or `//`: `uZ:1234,//x@broker1:9092` is
///   `[unreadable],//broker1:9092`, since `uZ:1234,//x` may be one password. The cost is the
///   first host of a list where only a later URL carries credentials:
///   `nats://a:4222,nats://u:p@b:4222` is `nats://[unreadable],nats://b:4222`. An element
///   holding an `@` of its own is exempt from this rule, so
///   `nats://u:p@a:4222,nats://u:p@b:4222` reads in full.
/// - An element after any element holding a `?` or `#` is `[unreadable]`, its scheme included: a
///   query or fragment value may hold a comma, so `nats://h:4222?token=K,//K:1` is
///   `nats://h:4222,[unreadable]`, and `nats://h:4222?t=a,K://b:1` is `nats://h:4222,[unreadable]`.
///   The cost is every element after the first `?` or `#`: `nats://h:4222?x=1,nats://g:4222` is
///   `nats://h:4222,[unreadable]`.
/// - An element opening with a scheme or `//` starts a new URL, and until the next such element an
///   element is also `[unreadable]` when a later one holds an `@`, which its kept text could
///   precede: `nats://u:12,34@h:4222`, a password holding a comma, is `nats://[unreadable],h:4222`.
///
/// Two readings still print part of a secret. Each element is read as [`setting_url`] reads it, so
/// an element opening with a scheme token and `://` is reported under that scheme, also where the
/// token is part of a password running on from the element before: `u:12,ab://x@h:1` is
/// `[unreadable],ab://h:1`. A password holding an `@` and then `,//` or `,scheme://` leaves an
/// element holding an `@` of its own, exempt from the first rule: `P@Q,//R@h` is `Q,//h`.
pub(crate) fn setting_url_list(list: &str) -> String {
    let elements: Vec<&str> = list.split(',').map(str::trim).collect();
    let mut url = 0;
    let urls: Vec<usize> = elements
        .iter()
        .enumerate()
        .map(|(i, element)| {
            if i > 0 && opens_url(element) {
                url += 1;
            }
            url
        })
        .collect();
    let mut at_after = vec![false; elements.len()];
    for i in (0..elements.len().saturating_sub(1)).rev() {
        at_after[i] = at_after[i + 1] || elements[i + 1].contains('@');
    }
    let reported: Vec<String> = elements
        .iter()
        .enumerate()
        .map(|(i, element)| {
            let same = |j: &usize| urls[*j] == urls[i];
            let at_follows = (i + 1..elements.len()).filter(same).any(|j| elements[j].contains('@'));
            if elements[..i].iter().any(|earlier| earlier.contains(['?', '#'])) {
                // A scheme token here may be the start of a query or fragment value's tail.
                return String::from("[unreadable]");
            }
            let before_credentials = !element.contains('@') && at_after[i];
            report(element, at_follows || before_credentials)
        })
        .collect();
    reported.join(",")
}

/// Whether `element` opens with a scheme and `://`, or with `//`.
fn opens_url(element: &str) -> bool {
    let element = element.trim_matches(|c: char| c <= ' ');
    element.starts_with("//") || element.find("://").is_some_and(|at| is_scheme(&element[..at]))
}

/// [`setting_url`]'s reading of `url`, `[unreadable]` also when `unreadable`.
fn report(url: &str, unreadable: bool) -> String {
    const UNREADABLE: &str = "[unreadable]";
    // As the WHATWG parser the clients use reads it: no leading or trailing control or space,
    // and no tab or newline anywhere.
    let whole: String = url.trim_matches(|c: char| c <= ' ').chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    let url = &whole[..whole.find(['?', '#']).unwrap_or(whole.len())];
    let (scheme, rest) = match url.find("://") {
        Some(at) if is_scheme(&url[..at]) => url.split_at(at + "://".len()),
        _ if url.starts_with("//") => url.split_at("//".len()),
        _ => ("", url),
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host_at = authority.rfind('@').map_or(0, |at| at + 1);
    let host = &authority[host_at..];
    let kept_from = scheme.len() + host_at;
    let readable = port_of(host).is_some() && !whole[kept_from..].contains('@') && !unreadable;
    if readable { format!("{scheme}{host}{path}") } else { format!("{scheme}{UNREADABLE}") }
}

/// RFC 3986's `scheme`: a letter, then letters, digits, `+`, `-` and `.`.
fn is_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic()) && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The port of `host[:port]` or `[v6][:port]`, empty when there is none, or `None` when the text
/// is no such authority: a port that is not digits, or a colon outside brackets in the host.
fn port_of(host: &str) -> Option<&str> {
    let after = match host.strip_prefix('[') {
        Some(inner) => &inner[inner.find(']')? + 1..],
        None => host,
    };
    let port = match after.rfind(':') {
        Some(at) if after[..at].contains(':') => return None,
        Some(at) => &after[at + 1..],
        None if host.starts_with('[') && !after.is_empty() => return None,
        None => "",
    };
    port.bytes().all(|b| b.is_ascii_digit()).then_some(port)
}

pub(crate) fn scrub(secrets: &SecretRegistry, text: &str) -> String {
    scrub_text(secrets, text).into_owned()
}

/// [`scrub`], borrowing `text` back when nothing in it is replaced: no registered secret is in it
/// and it holds no `://`.
pub(crate) fn scrub_text<'t>(secrets: &SecretRegistry, text: &'t str) -> Cow<'t, str> {
    let replaced = secrets.replace(text);
    if !replaced.contains("://") {
        return replaced;
    }
    let stripped = strip_userinfo(&replaced);
    if stripped == *replaced { replaced } else { Cow::Owned(stripped) }
}

/// Bounded, in case a `source()` chain loops back on itself.
const MAX_CHAIN: usize = 32;

/// A [`Permanent`](crate::Permanent) is a classification `is_permanent` reads, so its label is
/// left out and the text reads as the error it wraps.
fn chain_text(error: &(dyn Error + 'static)) -> String {
    let mut head = error;
    let mut links = 0;
    while head.is::<crate::Permanent>()
        && links < MAX_CHAIN
        && let Some(wrapped) = head.source()
    {
        head = wrapped;
        links += 1;
    }
    let mut text = head.to_string();
    let mut next = head.source();
    while let Some(cause) = next {
        if links == MAX_CHAIN {
            break;
        }
        let message = cause.to_string();
        if !cause.is::<crate::Permanent>() && !message.is_empty() && !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        next = cause.source();
        links += 1;
    }
    text
}

/// What a panic payload becomes inside a `Redacted`: the message, unredacted, reached only
/// through `original`. `is_panic` recognises a `Redacted` holding one.
#[derive(Debug)]
pub(crate) struct PanicMessage(String);

impl fmt::Display for PanicMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for PanicMessage {}

#[cfg(test)]
mod text {
    use std::borrow::Cow;

    use super::{SecretRegistry, scrub_text};

    fn registry(secrets: &[&str]) -> SecretRegistry {
        let mut registry = SecretRegistry::default();
        for secret in secrets {
            registry.register((*secret).to_owned());
        }
        registry
    }

    /// Planted break: `replace` testing every secret at every position from the first byte of
    /// the text only, which leaves the second occurrence in place.
    #[test]
    fn every_occurrence_is_replaced_and_the_rest_kept_byte_for_byte() {
        let secrets = registry(&["s3cr3t-token-xyz"]);
        let text = "\u{e9}key s3cr3t-token-xyz refused; s3cr3t-token-xyz again \u{1F600}";
        assert_eq!(scrub_text(&secrets, text), "\u{e9}key [redacted] refused; [redacted] again \u{1F600}");
    }

    /// The longer of two overlapping secrets is replaced whole, whichever was registered first.
    #[test]
    fn a_secret_holding_another_is_replaced_whole() {
        for order in [["token", "token-xyz"], ["token-xyz", "token"]] {
            assert_eq!(scrub_text(&registry(&order), "a token-xyz and a token"), "a [redacted] and a [redacted]", "{order:?}");
        }
    }

    /// A secret under four characters is not matched, counted in `char`s: three multi-byte
    /// characters are not matched either, and four ASCII ones are. Planted break: the floor
    /// counted in bytes.
    #[test]
    fn a_secret_under_four_characters_is_not_matched() {
        let secrets = registry(&["abc", "\u{e9}\u{e9}\u{e9}", "abcd"]);
        assert_eq!(scrub_text(&secrets, "abc \u{e9}\u{e9}\u{e9} abcd"), "abc \u{e9}\u{e9}\u{e9} [redacted]");
    }

    /// Nothing replaced, nothing copied: a registry with no secret long enough to match, a text
    /// holding none, and a URL whose authority carries no userinfo all come back borrowed.
    #[test]
    fn a_text_with_nothing_to_replace_comes_back_borrowed() {
        let empty = SecretRegistry::default();
        let short = registry(&["abc"]);
        let long = registry(&["s3cr3t-token-xyz"]);
        for (secrets, text) in [(&empty, "key abc"), (&short, "key abc"), (&long, "no secret here"), (&long, "see https://host/path")] {
            assert!(matches!(scrub_text(secrets, text), Cow::Borrowed(_)), "{text}");
        }
        assert_eq!(scrub_text(&empty, "see https://user:pw@host/path"), "see https://[redacted]@host/path");
    }
}

#[cfg(test)]
mod tests {
    use super::{setting_url, setting_url_list};

    #[test]
    fn a_setting_url_keeps_scheme_host_port_and_path() {
        assert_eq!(setting_url("redis://cache:6379/2"), "redis://cache:6379/2");
        assert_eq!(setting_url("https://collector:4318/v1/traces"), "https://collector:4318/v1/traces");
        assert_eq!(setting_url("http://a:4318"), "http://a:4318");
    }

    #[test]
    fn a_setting_url_drops_the_userinfo_the_query_and_the_fragment() {
        assert_eq!(setting_url("redis://user:pw-in-userinfo@cache:6379/2?pass=pw-in-query#frag"), "redis://cache:6379/2");
        assert_eq!(setting_url("https://collector:4318/v1?api_key=key-in-query"), "https://collector:4318/v1");
        assert_eq!(setting_url("https://collector:4318#frag"), "https://collector:4318");
        assert_eq!(setting_url("https://collector:4318?a=b#frag"), "https://collector:4318");
    }

    /// An `@` after the host, in the path, the query or the fragment, may close a userinfo holding
    /// an unencoded `/`, `?` or `#`, which would make the host a fragment of it, so the authority
    /// is not reported. Planted break: only the path searched for an `@`.
    #[test]
    fn an_at_sign_past_the_host_leaves_the_authority_unreadable() {
        assert_eq!(setting_url("https://collector:4318/team@example/v1"), "https://[unreadable]");
        assert_eq!(setting_url("http://host?login=me@corp"), "http://[unreadable]");
        assert_eq!(setting_url("http://host#me@corp"), "http://[unreadable]");
        assert_eq!(setting_url("redis://u:p@host?x=a@b"), "redis://[unreadable]");
    }

    #[test]
    fn a_unix_socket_url_keeps_its_path_and_drops_its_query() {
        assert_eq!(setting_url("redis+unix:///run/redis.sock?pass=pw-in-query&db=1"), "redis+unix:///run/redis.sock");
        assert_eq!(setting_url("unix:///tmp/redis.sock"), "unix:///tmp/redis.sock");
        assert_eq!(setting_url("redis+unix://:pw@/run/redis.sock"), "redis+unix:///run/redis.sock");
    }

    #[test]
    fn an_ipv6_host_is_kept_whole() {
        assert_eq!(setting_url("redis://[::1]:6379/0"), "redis://[::1]:6379/0");
        assert_eq!(setting_url("redis://:pw@[2001:db8::1]:6379/0?pass=x"), "redis://[2001:db8::1]:6379/0");
        assert_eq!(setting_url("http://user:pw@[fe80::1%25en0]:4318"), "http://[fe80::1%25en0]:4318");
    }

    /// Without `://` the value is read from its authority.
    #[test]
    fn a_value_without_a_scheme_is_read_from_its_authority() {
        assert_eq!(setting_url("cache:6379"), "cache:6379");
        assert_eq!(setting_url("key@cache:6379/1?pass=x"), "cache:6379/1");
        assert_eq!(setting_url("unix:/tmp/redis.sock?pass=x"), "unix:/tmp/redis.sock");
        assert_eq!(setting_url(""), "");
    }

    /// The last `@` of the authority ends the userinfo, so an unencoded `@` in a password is
    /// still left out.
    #[test]
    fn the_last_at_sign_of_the_authority_ends_the_userinfo() {
        assert_eq!(setting_url("redis://user:p@ss@cache:6379"), "redis://cache:6379");
    }

    /// An unencoded `/`, `?` or `#` in a password ends the authority inside it: no part of the
    /// password is reported. Planted break: the authority reported as read.
    #[test]
    fn a_password_cut_by_a_delimiter_is_not_reported() {
        for url in [
            "redis://:pa/ss-secret@cache:6379/0",
            "redis://user:pa/ss-secret@cache:6379/0",
            "redis://user:pa?ss-secret@cache:6379",
            "redis://user:pa#ss-secret@cache:6379",
            "redis://user:/ss-secret@cache:6379",
            "redis://u:x@y/ss-secret@cache:6379",
        ] {
            let reported = setting_url(url);
            assert!(!reported.contains("pa") && !reported.contains("secret"), "{url} -> {reported}");
        }
    }

    /// What precedes an unencoded `?` or `#` in a userinfo reads as a host, or as a host and a port
    /// of digits, and the `@` after it leaves it unreadable. Planted break: the query and fragment
    /// not searched.
    #[test]
    fn a_userinfo_cut_into_a_host_and_port_is_unreadable() {
        assert_eq!(setting_url("redis://token?x@cache"), "redis://[unreadable]");
        assert_eq!(setting_url("redis://token#x@cache"), "redis://[unreadable]");
        assert_eq!(setting_url("redis://user:12?x@cache"), "redis://[unreadable]");
        assert_eq!(setting_url("amqp://u:12?34@h/v"), "amqp://[unreadable]");
        assert_eq!(setting_url("redis://token/x@cache"), "redis://[unreadable]");
    }

    /// The forms a deployment writes keep their host: userinfo before it, a query holding no `@`.
    #[test]
    fn a_url_with_userinfo_and_a_query_keeps_its_host() {
        assert_eq!(setting_url("amqp://user:pass@host:5672/vhost"), "amqp://host:5672/vhost");
        assert_eq!(setting_url("redis://:pw@[::1]:6379/0?password=pw"), "redis://[::1]:6379/0");
        assert_eq!(setting_url("https://collector:4318/v1?api_key=k#frag"), "https://collector:4318/v1");
    }

    /// An element of a comma-separated list could continue the element before it, a comma inside a
    /// password or a query value, until an element opens with a scheme. Planted breaks: each element
    /// read alone; a scheme not opening a new URL.
    #[test]
    fn a_list_element_that_could_continue_a_password_or_a_query_is_unreadable() {
        assert_eq!(setting_url_list("nats://u:12,34@h:4222"), "nats://[unreadable],h:4222");
        assert_eq!(setting_url_list("u:12,34@h:9092"), "[unreadable],h:9092");
        assert_eq!(setting_url_list("nats://u:p@a:4222, nats://u:p@b:4222"), "nats://a:4222,nats://b:4222");
        assert_eq!(setting_url_list("a:9092,b:9092"), "a:9092,b:9092");
        assert_eq!(setting_url_list("u:p@a:9092,b:9092"), "a:9092,b:9092");
        // A password holding an unencoded `@` and a comma: `p@a:1,2`.
        assert_eq!(setting_url_list("u:p@a:1,2@b:9092"), "[unreadable],b:9092");
        assert_eq!(setting_url_list("nats://u:p@a:1,2@b:4222"), "nats://[unreadable],b:4222");
        // A query value holding a comma.
        assert_eq!(setting_url_list("nats://h:4222?token=a,b"), "nats://h:4222,[unreadable]");
        // The cost of the second query rule: the second host of a list after a query.
        assert_eq!(setting_url_list("nats://h:4222?x=1,nats://g:4222"), "nats://h:4222,[unreadable]");
        assert_eq!(setting_url_list("nats://h:4222?token=K,//K:1"), "nats://h:4222,[unreadable]");
        assert_eq!(setting_url_list("nats://h:4222#K,nats://K:1"), "nats://h:4222,[unreadable]");
        // A scheme token after the cut may be part of the value.
        assert_eq!(setting_url_list("nats://h:4222?t=a,K://b:1"), "nats://h:4222,[unreadable]");
        assert_eq!(setting_url_list("u:p@broker1:9092,ssl://u:p@broker2:9093,broker3:9094"), "broker1:9092,ssl://broker2:9093,broker3:9094");
        // A password holding `,//` or `,scheme://`: the element before an `@` is not reported.
        assert_eq!(setting_url_list("uZ:1234,//x@broker1:9092"), "[unreadable],//broker1:9092");
        assert_eq!(setting_url_list("uZ:1234,nats://x@broker1:9092"), "[unreadable],nats://broker1:9092");
        // The cost: the first host of a list where only a later URL carries credentials.
        assert_eq!(setting_url_list("nats://a:4222,nats://u:p@b:4222"), "nats://[unreadable],nats://b:4222");
        assert_eq!(setting_url_list("nats://u:p@a:4222,nats://b:4222"), "nats://a:4222,nats://b:4222");
    }

    /// A leading `//` opens an authority, and a `://` after anything but a scheme does not.
    /// Planted break: only `://` opening the authority.
    #[test]
    fn a_network_path_and_a_late_separator_are_read_from_the_authority() {
        assert_eq!(setting_url("//user:pw@cache:6379/1"), "//cache:6379/1");
        assert_eq!(setting_url("key@cache/x://y"), "cache/x://y");
        // A userinfo opening with a scheme token and `://` is read as the scheme it spells.
        assert_eq!(setting_url("Q://9@billing:7000"), "Q://billing:7000");
        assert_eq!(setting_url("redis:\0//user:pw@cache"), "[unreadable]");
        assert_eq!(setting_url(" re\tdis://user:pw@cache:6379/0\n"), "redis://cache:6379/0");
    }

    /// Generated URLs and lists whose user names and secrets are drawn from an alphabet no host,
    /// port, path or key uses, uppercase letters and the digits 5 to 9, with `:`, `@`, `,`, `?`,
    /// `#` and `/` among the secret's characters and inserted raw at random places. A report
    /// holding a character of that alphabet printed part of a credential. A scheme token opening a
    /// report's element is the one place a credential's text may print (`Q://9@h:1` is scheme
    /// `Q`), so a scheme is set aside before the check. Planted breaks: the
    /// query and fragment not searched for an `@`; a list's elements read alone.
    #[test]
    fn no_generated_credential_reaches_the_report_outside_a_scheme() {
        struct Rng(u64);
        impl Rng {
            fn below(&mut self, n: usize) -> usize {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                (self.0 % n as u64) as usize
            }
            fn chance(&mut self, pct: usize) -> bool {
                self.below(100) < pct
            }
            fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
                items[self.below(items.len())]
            }
            fn text(&mut self, alphabet: &[u8], max: usize) -> String {
                let n = 1 + self.below(max);
                (0..n).map(|_| alphabet[self.below(alphabet.len())] as char).collect()
            }
        }
        const SECRET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ56789:@,?#/;=!*.-_~$&+% []";
        const RAW: &[u8] = b":@,?#/;=[]% ";
        fn url(r: &mut Rng, scheme_pct: usize) -> String {
            let mut s = String::new();
            if r.chance(scheme_pct) {
                s.push_str(r.pick(&["nats://", "redis://", "amqp://", "mqtt://", "http://", "tls://", "//"]));
            }
            let user = r.text(b"ABCDEFGHJKLMNPQRSTUVWXYZ", 5);
            match r.below(5) {
                0 => {}
                1 => s.push_str(&format!("{user}@")),
                2 => s.push_str(&format!("{user}:{}@", r.text(SECRET, 10))),
                3 => s.push_str(&format!(":{}@", r.text(SECRET, 10))),
                _ => s.push_str(&format!("{user}{}@", r.text(SECRET, 10))),
            }
            s.push_str(r.pick(&["h", "cache", "a", "b.c", "[::1]", "[2001:db4::4]", "10.0.0.1"]));
            if r.chance(70) {
                s.push_str(r.pick(&[":1", ":4222", ":1234", ":0", ":12"]));
            }
            if r.chance(30) {
                s.push_str(r.pick(&["/", "/v", "/%2f", "/0"]));
            }
            if r.chance(25) {
                s.push_str(&format!("?{}={}", r.pick(&["password", "q", "login"]), r.text(SECRET, 10)));
            }
            if r.chance(15) {
                s.push_str(&format!("#{}", r.text(SECRET, 10)));
            }
            s
        }
        fn mutate(r: &mut Rng, s: &mut String) {
            for _ in 0..r.below(3) {
                let at: Vec<usize> = s.char_indices().map(|(i, _)| i).chain([s.len()]).collect();
                let at = at[r.below(at.len())];
                s.insert(at, RAW[r.below(RAW.len())] as char);
            }
        }
        fn leaks(report: &str) -> bool {
            report.split(',').any(|element| {
                let rest = match element.find("://") {
                    Some(at) if super::is_scheme(&element[..at]) => &element[at + 3..],
                    _ => element,
                };
                rest.replace("[unreadable]", "").chars().any(|c| c.is_ascii_uppercase() || ('5'..='9').contains(&c))
            })
        }
        assert!(leaks("nats://h:4222,U:12") && leaks("redis://h/x5") && !leaks("HX://[unreadable],h:4222"), "the leak check is broken");

        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let mut leaked = Vec::new();
        for _ in 0..4000 {
            let mut single = url(&mut r, 80);
            if r.chance(50) {
                mutate(&mut r, &mut single);
            }
            let reported = setting_url(&single);
            if leaks(&reported) {
                leaked.push((single, reported));
            }
            let scheme_pct = [0, 50, 100][r.below(3)];
            let mut list = (0..1 + r.below(4)).map(|_| url(&mut r, scheme_pct)).collect::<Vec<_>>().join(if r.chance(20) { ", " } else { "," });
            if r.chance(50) {
                mutate(&mut r, &mut list);
            }
            let reported = setting_url_list(&list);
            if leaks(&reported) {
                leaked.push((list, reported));
            }
        }
        assert!(leaked.is_empty(), "{} reports printed part of a credential, the first {:?}", leaked.len(), leaked.first());
    }

    /// The list rule without the clause that makes an element holding no `@` `[unreadable]` ahead
    /// of any later `@`: an oracle check, so the exhaustive test shows it catches the shapes that
    /// clause covers.
    fn list_before_the_credentials_rule(list: &str) -> String {
        let elements: Vec<&str> = list.split(',').map(str::trim).collect();
        let mut url = 0;
        let urls: Vec<usize> = elements
            .iter()
            .enumerate()
            .map(|(i, element)| {
                if i > 0 && super::opens_url(element) {
                    url += 1;
                }
                url
            })
            .collect();
        let reported: Vec<String> = elements
            .iter()
            .enumerate()
            .map(|(i, element)| {
                let same = |j: &usize| urls[*j] == urls[i];
                let at_follows = (i + 1..elements.len()).filter(same).any(|j| elements[j].contains('@'));
                let cut_precedes = (0..i).filter(same).any(|j| elements[j].contains(['?', '#']));
                super::report(element, at_follows || cut_precedes)
            })
            .collect();
        reported.join(",")
    }

    /// Whether `output` prints the marker `K` anywhere but in the scheme token that opens one of
    /// its comma-separated elements. A scheme token is a letter followed by letters, digits, `+`,
    /// `-` or `.`, then `://`: text that reads as one is the scheme it spells (`K://9@h:1` is
    /// scheme `K`, user `9`), the one reading of a userinfo the report may print. The oracle
    /// shares no code with the functions it checks.
    fn prints_the_marker(output: &str) -> bool {
        output.replace("[unreadable]", "").split(',').any(|element| {
            let rest = match element.split_once("://") {
                Some((token, rest))
                    if token.starts_with(|c: char| c.is_ascii_alphabetic())
                        && token.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
                {
                    rest
                }
                _ => element,
            };
            rest.contains('K')
        })
    }

    /// The list rule without the clause that makes every element after a `?` or `#`
    /// `[unreadable]`: only the elements of the URL the cut sits in are, so a `//` or a scheme ends
    /// its reach. An oracle check, so the enumeration shows it catches the shapes that clause
    /// covers.
    fn list_before_the_cut_rule(list: &str) -> String {
        let elements: Vec<&str> = list.split(',').map(str::trim).collect();
        let mut url = 0;
        let urls: Vec<usize> = elements
            .iter()
            .enumerate()
            .map(|(i, element)| {
                if i > 0 && super::opens_url(element) {
                    url += 1;
                }
                url
            })
            .collect();
        let reported: Vec<String> = elements
            .iter()
            .enumerate()
            .map(|(i, element)| {
                let same = |j: &usize| urls[*j] == urls[i];
                let at_follows = (i + 1..elements.len()).filter(same).any(|j| elements[j].contains('@'));
                let cut_precedes = (0..i).filter(same).any(|j| elements[j].contains(['?', '#']));
                let before_credentials = !element.contains('@') && elements[i + 1..].iter().any(|later| later.contains('@'));
                super::report(element, at_follows || cut_precedes || before_credentials)
            })
            .collect();
        reported.join(",")
    }

    /// Whether a userinfo holds an `@` before a `,`. `P@Q,//R@h` reads as one URL with the userinfo
    /// `P@Q,//R`, and as two, `P@Q` and `//R@h`, in which `Q` is a host; an element holding an `@`
    /// of its own is reported as the host it reads as, so that second reading prints `Q`. The
    /// enumeration leaves these userinfos out.
    fn reads_as_two_urls(user: &str) -> bool {
        user.find('@').is_some_and(|at| user[at..].contains(','))
    }

    /// Every string of up to `max` characters over `K x : / @ , ? #`, the empty string first.
    fn strings(max: usize) -> Vec<String> {
        const ALPHABET: [char; 8] = ['K', 'x', ':', '/', '@', ',', '?', '#'];
        let mut all = vec![String::new()];
        let mut from = 0;
        for _ in 0..max {
            let to = all.len();
            for i in from..to {
                for c in ALPHABET {
                    all.push(format!("{}{c}", all[i]));
                }
            }
            from = to;
        }
        all
    }

    /// A query or fragment value of a URL or a list, printed nowhere, a scheme position included.
    const IN_A_QUERY: [&str; 6] = [
        "nats://h:4222?t={}:1",
        "nats://h:4222#{}:1",
        "h:4222?t={}:1",
        "nats://h:4222?t={},nats://x:1",
        "nats://h:4222#{},x:1",
        "a:1,h:4222?t={}:1",
    ];

    const ONE_SLOT: [&str; 13] = [
        "{}@billing:7000",
        "tcp://{}@billing:7000",
        "//{}@billing:7000",
        "{}@[::1]:7000",
        "tcp://{}@[::1]:7000/p",
        "a:1,{}@b:2",
        "nats://a:4222,{}@b:4222",
        "{}@b:2,c:3",
        "nats://{}@b:2,nats://c:3",
        "//{}@h:1,x:2",
        "{}@[::1]:7000,[::1]:7001",
        "nats://a:1,nats://{}@b:2",
        "[::1]:1,//{}@h:1",
    ];

    const TWO_SLOTS: [&str; 4] = ["{}@a:1,{}@b:2", "nats://{}@a:1,nats://{}@b:2", "{}@a:1,nats://{}@b:2", "nats://{}@a:1,//{}@[::1]:2"];

    /// A userinfo is every string over `K x : / @ , ? #` and carries the marker `K`, in one or two
    /// places of a URL or a list. Neither function prints the marker outside a scheme token that
    /// opens an element, whatever the userinfo holds: a comma, a `//`, a `scheme://`, an `@`, a
    /// `?`; the userinfos that read as two URLs (`reads_as_two_urls`) are the one set left out. The
    /// same strings, all of them, fill a query or a fragment (`IN_A_QUERY`), whose marker prints
    /// nowhere, a scheme position included. Planted breaks: the rule that makes an element holding
    /// no `@` unreadable ahead of any later `@` removed; the rule that makes every element after a
    /// `?` or `#` unreadable removed, or keeping its scheme; `report` ignoring its `unreadable`
    /// argument.
    #[test]
    fn no_userinfo_over_a_small_alphabet_prints_its_marker_outside_a_scheme() {
        assert!(prints_the_marker("nats://h:4222,K:12") && prints_the_marker("redis://h/xK") && !prints_the_marker("K://[unreadable],h:4222"));
        let singles: Vec<String> = strings(5).into_iter().filter(|user| !reads_as_two_urls(user)).collect();
        let pairs: Vec<String> = strings(3).into_iter().filter(|user| !reads_as_two_urls(user)).collect();
        let mut leaked = Vec::new();
        for user in &singles {
            for template in ONE_SLOT {
                let text = template.replace("{}", user);
                for reported in [setting_url(&text), setting_url_list(&text)] {
                    if prints_the_marker(&reported) {
                        leaked.push((text.clone(), reported));
                    }
                }
            }
        }
        for value in strings(5) {
            for template in IN_A_QUERY {
                let text = template.replace("{}", &value);
                for reported in [setting_url(&text), setting_url_list(&text)] {
                    if reported.contains('K') {
                        leaked.push((text.clone(), reported));
                    }
                }
            }
        }
        for first in &pairs {
            for second in &pairs {
                for template in TWO_SLOTS {
                    let text = template.replacen("{}", first, 1).replacen("{}", second, 1);
                    let reported = setting_url_list(&text);
                    if prints_the_marker(&reported) {
                        leaked.push((text, reported));
                    }
                }
            }
        }
        assert!(leaked.is_empty(), "{} reports printed the marker, the first {:?}", leaked.len(), &leaked[..leaked.len().min(5)]);
    }

    /// The same enumeration against the list rule without the credentials clause: it prints the
    /// marker for the shapes that clause closes, so the oracle is strong enough to see them.
    #[test]
    fn the_previous_list_rule_prints_the_marker_the_enumeration_looks_for() {
        for text in ["K:1,//x@broker1:9092", "K:1,nats://x@broker1:9092", "xK,//@h:1"] {
            let reported = list_before_the_credentials_rule(text);
            assert!(prints_the_marker(&reported), "{text} -> {reported}");
            assert!(!prints_the_marker(&setting_url_list(text)), "{text} -> {}", setting_url_list(text));
        }
        let leaked = strings(4).iter().filter(|user| ONE_SLOT.iter().any(|t| prints_the_marker(&list_before_the_credentials_rule(&t.replace("{}", user))))).count();
        assert!(leaked > 0);
    }

    /// The same enumeration against the list rule without the cut clause: a query or fragment
    /// holding `,//` or `,scheme://` prints its tail as the next URL, so the oracle sees it, and
    /// the full rule does not print it.
    #[test]
    fn the_list_rule_before_the_cut_clause_prints_a_query_tail() {
        for text in ["nats://h:4222?token=K,//K:1", "nats://h:4222#K,nats://K:1", "h:4222?t=K,//K:1"] {
            let reported = list_before_the_cut_rule(text);
            assert!(prints_the_marker(&reported), "{text} -> {reported}");
            assert!(!prints_the_marker(&setting_url_list(text)), "{text} -> {}", setting_url_list(text));
        }
        let leaked = strings(4).iter().filter(|user| IN_A_QUERY.iter().any(|t| prints_the_marker(&list_before_the_cut_rule(&t.replace("{}", user))))).count();
        assert!(leaked > 0);
    }
}
