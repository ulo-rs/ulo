//! The one way every transport builds its `prepare` failure: the configuration refusal a server
//! answers before it binds anything, reported by `listen()` as `StartupError::Configure`.
//!
//! A server's `prepare` collects what it finds into [`Failures`] and answers
//! [`Failures::into_error`], a `PrepareError` naming every type its failures name, so the startup
//! report writes each type against every transport's failures: by its last path segment, and in
//! full only where another type in the report prints alike. [`zero_bound`] and [`zero_count`] are
//! the refusals of a setting that would refuse everything it governs, with one hint per type on
//! every transport.
//!
//! ```
//! # use ulo::Bound;
//! # use ulo_transport::prepare::{zero_bound, zero_count, Failures};
//! # use ulo_transport::Count;
//! # struct Link { max_inflight: Count, ping_interval: Bound }
//! # impl Link {
//! # fn prepare(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! let mut failures = Failures::new();
//! failures.extend(zero_count("max_inflight", self.max_inflight, "shed every call"));
//! failures.extend(zero_bound("ping_interval", self.ping_interval, "close every connection before its first ping"));
//! if !failures.is_empty() {
//!     return Err(failures.into_error().into());
//! }
//! # Ok(())
//! # }
//! # }
//! ```

use std::collections::HashSet;
use std::fmt;
use std::panic::Location;
use std::time::Duration;

use ulo::{Bound, BoxError, PrepareEntry, PrepareError, TypeName, Unreached};

use crate::count::Count;

/// `error`, or the error inside each `Permanent` wrapping it.
fn unmarked<'e>(error: &'e (dyn std::error::Error + 'static)) -> &'e (dyn std::error::Error + 'static) {
    let mut shown = error;
    for _ in 0..32 {
        match shown.source() {
            Some(wrapped) if shown.is::<ulo::Permanent>() => shown = wrapped,
            _ => break,
        }
    }
    shown
}

/// Whether `error` or an error down its `source()` chain is a `Permanent`.
fn carries_permanent(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    // A bound on the walk: a `source()` chain can be cyclic.
    for _ in 0..32 {
        match next {
            Some(e) if e.is::<ulo::Permanent>() => return true,
            Some(e) => next = e.source(),
            None => return false,
        }
    }
    false
}

/// The failures of one `prepare`, in the order found. Anything `Into<Failure>` goes in: a
/// [`Failure`], a `String` or `&str` naming no type, a `PrepareError`; `Extend` takes the
/// `Option<Failure>` that [`zero_bound`] and [`zero_count`] answer.
#[derive(Default)]
pub struct Failures(Vec<Failure>);

impl Failures {
    /// No failures.
    pub fn new() -> Self {
        Failures::default()
    }

    /// Adds `failure` after those already found.
    pub fn push(&mut self, failure: impl Into<Failure>) {
        self.0.push(failure.into());
    }

    /// A failure another component answered as a `BoxError`: an upgrade handler's `prepare`, a
    /// link's. A `PrepareError` keeps its names, which enter the report's naming pass, and its
    /// entries; any other error keeps its text.
    pub fn push_error(&mut self, error: BoxError) {
        self.0.push(Failure::from_error(error));
    }

    /// A failure a link answered from its `prepare`, `link` being its `Link::NAME`. The report
    /// writes it as the text behind "link `nats`: " and every entry it lists without a subject of its own
    /// takes the name as its subject.
    pub fn push_link_error(&mut self, link: &str, error: BoxError) {
        self.0.push(Failure::from_error(error).in_link(link));
    }

    /// Whether nothing failed.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The number of failures.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The error `prepare` answers, which `listen()` reports as one `StartupError::Configure`
    /// entry for the transport. It names every type the failures name, and writes one failure as
    /// its text and several as a list under "N problems:". It is marked permanent, which
    /// `ulo::is_permanent` reads as a start retrying cannot mend, when any failure came from an
    /// error carrying `ulo::Permanent` down its `source()` chain.
    pub fn into_error(self) -> PrepareError {
        let names: Vec<TypeName> = self.0.iter().flat_map(Failure::names).copied().collect();
        let entries: Vec<PrepareEntry> = self.0.iter().flat_map(Failure::entries).collect();
        let permanent = self.0.iter().any(|failure| failure.permanent);
        PrepareError::new(names, move |full| {
            let names = Names::new(full);
            match self.0.as_slice() {
                [] => "prepare failed".to_owned(),
                [failure] => failure.text(&names),
                failures => {
                    let mut text = format!("{} problems:", failures.len());
                    for failure in failures {
                        text.push_str("\n  - ");
                        text.push_str(&failure.text(&names));
                    }
                    text
                }
            }
        })
        .with_entries(entries)
        .with_permanent(permanent)
    }

    /// `Ok(())` with no failure, otherwise [`into_error`](Self::into_error) boxed: the tail of a
    /// `prepare`.
    pub fn into_result(self) -> Result<(), BoxError> {
        if self.is_empty() { Ok(()) } else { Err(Box::new(self.into_error())) }
    }
}

impl<F: Into<Failure>> Extend<F> for Failures {
    fn extend<I: IntoIterator<Item = F>>(&mut self, failures: I) {
        self.0.extend(failures.into_iter().map(Into::into));
    }
}

impl fmt::Debug for Failures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.0).finish()
    }
}

/// One failure of a `prepare`. One naming types is written only when the report is, since
/// whether a type prints by its full path depends on every other type the report names.
///
/// A failure also carries what it is about as data, which `PrepareError::entries` hands on:
/// [`at`](Self::at) the source line that declared what failed, [`about`](Self::about) what that
/// is, [`scoped`](Self::scoped) the route scopes involved, [`because`](Self::because) why what
/// failed would never run.
///
/// ```
/// use std::panic::Location;
/// use ulo::TypeName;
/// use ulo_transport::prepare::{Failure, Failures};
///
/// struct AuthGuard;
///
/// let mut failures = Failures::new();
/// failures.push(
///     Failure::naming(vec![TypeName::of::<AuthGuard>()], |names| {
///         format!("`{}` is scoped to `/admin`, which no route serves", names.of(TypeName::of::<AuthGuard>()))
///     })
///     .at(Location::caller())
///     .about("guard")
///     .scoped(["/admin".to_owned()]),
/// );
/// let error = failures.into_error();
/// assert_eq!(error.entries().len(), 1);
/// assert_eq!(error.entries()[0].subject(), Some("guard"));
/// ```
pub struct Failure {
    inner: Inner,
    location: Option<&'static Location<'static>>,
    subject: Option<String>,
    scopes: Vec<String>,
    reason: Option<Unreached>,
    /// The entries of the `PrepareError` this failure came from, which it passes on whole.
    nested: Vec<PrepareEntry>,
    /// The error it came from carried a `Permanent`, which only its text would otherwise keep.
    permanent: bool,
    /// The link whose `prepare` answered it, written before the text and carried as the subject
    /// of each entry that has none.
    link: Option<String>,
}

enum Inner {
    Plain(String),
    Naming { names: Vec<TypeName>, text: Box<dyn Fn(&Names<'_>) -> String + Send + Sync> },
}

impl Failure {
    fn of(inner: Inner) -> Failure {
        Failure {
            inner,
            location: None,
            subject: None,
            scopes: Vec::new(),
            reason: None,
            nested: Vec::new(),
            permanent: false,
            link: None,
        }
    }

    /// A failure whose text names no type.
    pub fn plain(text: impl Into<String>) -> Failure {
        Failure::of(Inner::Plain(text.into()))
    }

    /// A failure naming the types in `names`, each written in `text` through [`Names::of`].
    pub fn naming(names: Vec<TypeName>, text: impl Fn(&Names<'_>) -> String + Send + Sync + 'static) -> Failure {
        Failure::of(Inner::Naming { names, text: Box::new(text) })
    }

    /// A failure from another component's error: a `PrepareError` keeps its names and entries and
    /// writes its text against the report's, any other error its `Display`, and a `Permanent` the
    /// `Display` of the error it wraps, the marker's label left out.
    pub fn from_error(error: BoxError) -> Failure {
        match error.downcast::<PrepareError>() {
            Ok(prepared) => {
                let names = prepared.names().to_vec();
                let nested = prepared.entries().to_vec();
                let permanent = prepared.is_permanent();
                let mut failure = Failure::naming(names, move |names| prepared.text(names.full));
                failure.nested = nested;
                failure.permanent = permanent;
                failure
            }
            Err(error) => {
                let permanent = carries_permanent(&*error);
                Failure { permanent, ..Failure::plain(unmarked(&*error).to_string()) }
            }
        }
    }

    /// The source line that declared what failed.
    pub fn at(mut self, location: &'static Location<'static>) -> Failure {
        self.location = Some(location);
        self
    }

    /// Marks the failure as a link's, `link` being its `Link::NAME`: the text is written behind
    /// "link `nats`: ", and the entries take `link` as their subject where they have none.
    pub fn in_link(mut self, link: impl Into<String>) -> Failure {
        self.link = Some(link.into());
        self
    }

    /// What failed, such as `"pre-dispatch entry"`.
    pub fn about(mut self, subject: impl Into<String>) -> Failure {
        self.subject = Some(subject.into());
        self
    }

    /// The route scopes the failure concerns, as written.
    pub fn scoped(mut self, scopes: impl IntoIterator<Item = String>) -> Failure {
        self.scopes = scopes.into_iter().collect();
        self
    }

    /// Why what failed would never run: a scope in [`scopes`](Self::scopes) its entry would never
    /// run for, a scoped entry with no scope, a handler its gateway never calls, or a route, scope,
    /// exclusion or upgrade path no request reaching it can match. The text is the caller's:
    /// `ulo_http::stage::unreached_scope` writes a scope's from the reason.
    pub fn because(mut self, reason: Unreached) -> Failure {
        self.reason = Some(reason);
        self
    }

    /// The types this failure names.
    pub fn names(&self) -> &[TypeName] {
        match &self.inner {
            Inner::Plain(_) => &[],
            Inner::Naming { names, .. } => names,
        }
    }

    /// What [`at`](Self::at) set.
    pub fn location(&self) -> Option<&'static Location<'static>> {
        self.location
    }

    /// What [`about`](Self::about) set.
    pub fn subject(&self) -> Option<&str> {
        self.subject.as_deref()
    }

    /// What [`scoped`](Self::scoped) set, empty when it was not called.
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// What [`because`](Self::because) set.
    pub fn reason(&self) -> Option<Unreached> {
        self.reason
    }

    /// This failure as the entries `PrepareError::entries` lists: its own, or the ones of the
    /// `PrepareError` it was made from.
    fn entries(&self) -> Vec<PrepareEntry> {
        if !self.nested.is_empty() {
            return match &self.link {
                None => self.nested.clone(),
                Some(link) => self
                    .nested
                    .iter()
                    .map(|entry| match entry.subject() {
                        Some(_) => entry.clone(),
                        None => entry.clone().about(link.clone()),
                    })
                    .collect(),
            };
        }
        let mut entry = PrepareEntry::new(self.names().iter().copied()).scoped(self.scopes.iter().cloned());
        if let Some(location) = self.location {
            entry = entry.at(location);
        }
        if let Some(subject) = self.subject.as_ref().or(self.link.as_ref()) {
            entry = entry.about(subject.clone());
        }
        if let Some(reason) = self.reason {
            entry = entry.because(reason);
        }
        vec![entry]
    }

    /// The text, each name written as `names` decides.
    pub fn text(&self, names: &Names<'_>) -> String {
        let text = match &self.inner {
            Inner::Plain(text) => text.clone(),
            Inner::Naming { text, .. } => text(names),
        };
        match &self.link {
            Some(link) => format!("link `{link}`: {text}"),
            None => text,
        }
    }
}

impl From<String> for Failure {
    fn from(text: String) -> Failure {
        Failure::plain(text)
    }
}

impl From<&str> for Failure {
    fn from(text: &str) -> Failure {
        Failure::plain(text)
    }
}

impl From<PrepareError> for Failure {
    fn from(error: PrepareError) -> Failure {
        Failure::from_error(Box::new(error))
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let full = TypeName::colliding(self.names().iter().copied());
        f.write_str(&self.text(&Names::new(&full)))
    }
}

/// How one report writes a type: the names whose short form another type in the report shares.
pub struct Names<'a> {
    full: &'a HashSet<TypeName>,
}

impl<'a> Names<'a> {
    /// The report's set of names to write in full, as `PrepareError`'s text closure receives it.
    pub fn new(full: &'a HashSet<TypeName>) -> Self {
        Names { full }
    }

    /// `User`, or `my_app::User` where another type in the report also prints as `User`.
    pub fn of(&self, name: TypeName) -> String {
        if self.full.contains(&name) { format!("{name:#}") } else { name.to_string() }
    }
}

/// The refusal of `Bound::After(Duration::ZERO)` on the setting `setting`, which would `effect`
/// before what it times could begin; `None` for any other bound. The hint names
/// `Bound::Unbounded`, the type's spelling of no bound:
///
/// ``.ping_interval(Bound::After(Duration::ZERO))` would close every connection before its first
/// ping; write `Bound::Unbounded` to turn the timeout off``
pub fn zero_bound(setting: &str, bound: Bound, effect: &str) -> Option<Failure> {
    (bound == Bound::After(Duration::ZERO)).then(|| {
        Failure::plain(format!(
            "`.{setting}(Bound::After(Duration::ZERO))` would {effect}; write `Bound::Unbounded` to turn the timeout off"
        ))
    })
}

/// The refusal of `Count::Max(0)` on the setting `setting`, which would `effect`; `None` for any
/// other count. The hint names `Count::Unlimited`, the type's spelling of no limit:
///
/// ``.max_inflight(Count::Max(0))` would shed every request; write `Count::Unlimited` to remove
/// the limit``
pub fn zero_count(setting: &str, count: Count, effect: &str) -> Option<Failure> {
    (count == Count::Max(0)).then(|| {
        Failure::plain(format!("`.{setting}(Count::Max(0))` would {effect}; write `Count::Unlimited` to remove the limit"))
    })
}
