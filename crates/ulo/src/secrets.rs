//! For the authors of configuration loaders and of module settings: the two ways a secret that
//! reaches a module through its configuration is kept out of the reports the graph writes.
//!
//! A loader deserialising configuration runs each deserialisation inside [`collect_secrets`] and
//! registers what it answers with [`CollectedSecrets::register`], so a `Secret<T>` read under
//! `#[serde(flatten)]` or `#[serde(untagged)]`, where no deserializer sees its name, is still
//! redacted. A module or exporter whose `Module::settings` report a URL writes it through
//! [`setting_url`] or [`setting_url_list`], so the comparison and the text of
//! [`WiringError::DifferingSettings`](crate::WiringError::DifferingSettings) carry no credential.
//!
//! A panic's message is printed by the process's panic hook before ulo catches the panic, and the
//! default hook prints it raw: a registered secret or a connection string's password in the
//! message reaches stderr unredacted, whatever ulo reports of the panic afterwards. An application
//! calling [`install_redacting_hook`](crate::panic::install_redacting_hook) at the start of `main`
//! replaces the default hook with one that prints the message through the secrets the process's
//! apps registered; ulo never replaces the hook itself.
//!
//! Semver applies to this module as to the rest of the crate's public API: from 0.1.0, a change
//! that breaks a caller is released under a new breaking version (`0.x` to `0.(x+1)` before 1.0).
//! A pre-release of 0.1.0 may break it, and Cargo takes a later pre-release of the same version
//! for a requirement on an earlier one, so a crate depending on a pre-release pins it with `=`.

use crate::module::def::ModuleDef;
use crate::redact::Secret;

/// `url` as a module setting reports it: its scheme, host, port and path, never its userinfo,
/// query or fragment, and its scheme and `[unreadable]` when it does not read as a scheme and an
/// authority, or when the text kept could precede an `@` of `url`, which would make it part of a
/// userinfo. Every integration crate whose `settings` report a URL writes it through this, so two
/// settings differing only in a credential compare equal and neither is printed.
///
/// ```
/// use ulo::secrets::setting_url;
///
/// assert_eq!(setting_url("redis://user:pw@cache:6379/2?pass=x#frag"), "redis://cache:6379/2");
/// assert_eq!(setting_url("redis://token/x@cache"), "redis://[unreadable]");
/// assert_eq!(setting_url("amqp://u:12?34@h/v"), "amqp://[unreadable]");
/// ```
///
/// A text with no scheme whose userinfo opens with a scheme token and `://` is read as written:
/// `Q://9@billing:7000` is scheme `Q` and user `9`, so the report is `Q://billing:7000`. The
/// scheme position is the only place text of the userinfo's start is printed.
///
/// ```
/// use ulo::secrets::setting_url;
///
/// assert_eq!(setting_url("Q://9@billing:7000"), "Q://billing:7000");
/// ```
pub fn setting_url(url: &str) -> String {
    crate::redact::setting_url(url)
}

/// A comma-separated list of URLs, as a client that splits it at its commas reads it, reported as
/// [`setting_url`] reports each element, joined with `,`. A comma may sit inside a password or a
/// query value, so what follows one may be the rest of the element before it.
///
/// An element holding no `@` is `[unreadable]` when any later element holds one, even one opening
/// with a scheme or `//`, because `uZ:1234,//x` may be one password. The cost is the first host of
/// a list where only a later URL carries credentials; an element holding an `@` of its own is
/// exempt. An element after any element holding a `?` or `#` is `[unreadable]` too, its scheme
/// included, because a query or fragment value may hold a comma and what follows it may read as a
/// scheme. The cost is every element after the first `?` or `#`. Beyond that, until an element opens
/// with a scheme or `//`, an element is `[unreadable]` when a later one holds an `@`: what it keeps
/// could be part of a userinfo.
///
/// Two readings still print text the list's writer may have meant as a secret. An element opening
/// with a scheme token and `://` is reported under that scheme, as [`setting_url`] reads it, also
/// where the token is part of a password running on from the element before: `u:12,ab://x@h:1` is
/// `[unreadable],ab://h:1`. A password holding an `@` and then `,//` or `,scheme://` leaves an
/// element holding an `@` of its own, exempt from the rule above: `P@Q,//R@h` is `Q,//h`.
///
/// ```
/// use ulo::secrets::setting_url_list;
///
/// assert_eq!(setting_url_list("nats://u:p@a:4222,nats://u:p@b:4222"), "nats://a:4222,nats://b:4222");
/// assert_eq!(setting_url_list("nats://u:12,34@h:4222"), "nats://[unreadable],h:4222");
/// assert_eq!(setting_url_list("nats://h:4222?token=a,b"), "nats://h:4222,[unreadable]");
/// // A password holding `,//`: the text before it is not reported.
/// assert_eq!(setting_url_list("uZ:1234,//x@broker1:9092"), "[unreadable],//broker1:9092");
/// // The cost: the first host, whose element carries no credential of its own, is lost.
/// assert_eq!(setting_url_list("nats://a:4222,nats://u:p@b:4222"), "nats://[unreadable],nats://b:4222");
/// // A query's tail, and every element after a query, is not reported.
/// assert_eq!(setting_url_list("nats://h:4222?token=K,//K:1"), "nats://h:4222,[unreadable]");
/// assert_eq!(setting_url_list("nats://h:4222?token=a,K://b"), "nats://h:4222,[unreadable]");
/// assert_eq!(setting_url_list("nats://h:4222?x=1,nats://g:4222"), "nats://h:4222,[unreadable]");
/// // The readings that still print part of a secret.
/// assert_eq!(setting_url_list("u:12,ab://x@h:1"), "[unreadable],ab://h:1");
/// assert_eq!(setting_url_list("P@Q,//R@h"), "Q,//h");
/// ```
pub fn setting_url_list(list: &str) -> String {
    crate::redact::setting_url_list(list)
}

/// Runs one synchronous deserialisation with the secret collector open on this thread, answering
/// its value and the secrets it read, as [`CollectedSecrets`] records them. `ulo-config` installs
/// it around each deserialisation it runs; `Secret<T>: Deserialize`, behind the `serde` feature,
/// writes into it, under `#[serde(flatten)]` and `#[serde(untagged)]` too. A collection open around
/// this one receives nothing of it. Without the `serde` feature nothing writes, and the answer is
/// empty. What it collects is also recorded for the hook
/// [`install_redacting_hook`](crate::panic::install_redacting_hook) installs, so a panic between
/// the load and the app's `wire` prints redacted under it.
///
/// A deserializer that hands a `Secret` its bare value, in place of answering
/// `deserialize_newtype_struct` with `visit_newtype_struct`, collects nothing: serde's
/// `IntoDeserializer` value deserializers and `MapDeserializer` are such. A loader built on one
/// registers each secret itself, with [`ModuleDef::secret`](crate::ModuleDef::secret).
pub fn collect_secrets<R>(f: impl FnOnce() -> R) -> (R, CollectedSecrets) {
    let (answer, texts) = crate::redact::collecting(f);
    crate::redact::record_for_process(&texts);
    (answer, CollectedSecrets { texts })
}

/// The secrets one [`collect_secrets`] call recorded: the text of each scalar a `Secret`'s inner
/// value was read from, whatever its type, so a `Secret<T>` whose `T` is not `Display` is
/// recorded by the text it was read from. A value read more than once is recorded once per read;
/// the registry skips a repeat. A scalar inside a sequence, a map, an enum or an `Option` the
/// `Secret` wraps is not recorded, nor is a `bool`, a unit or an empty text. `Debug` writes the
/// count alone.
#[derive(Clone, Default)]
pub struct CollectedSecrets {
    texts: Vec<String>,
}

impl CollectedSecrets {
    /// Registers each secret with the module through `m.secret(..)`, so the graph's redaction
    /// replaces it in every error the graph reports.
    pub fn register(self, m: &mut ModuleDef<'_>) {
        for text in self.texts {
            m.secret(&Secret::new(text));
        }
    }

    /// Appends `other`'s secrets, for a caller that runs several deserialisations and registers
    /// them together.
    pub fn append(&mut self, mut other: CollectedSecrets) {
        self.texts.append(&mut other.texts);
    }

    /// The recorded texts, for a caller that keeps them beside other secrets it registers later.
    pub fn texts(&self) -> &[String] {
        &self.texts
    }

    /// The number of texts recorded, repeats included.
    pub fn len(&self) -> usize {
        self.texts.len()
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.texts.is_empty()
    }
}

impl std::fmt::Debug for CollectedSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CollectedSecrets({} recorded)", self.texts.len())
    }
}
