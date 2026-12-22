//! [`Signal`], the name a shutdown's trigger carries.

use std::borrow::Cow;
use std::fmt;

/// The name of what started a shutdown: an OS signal (`"SIGTERM"`) or a reason a job gives
/// `close` (`"done"`).
///
/// The future given to [`App::serve`](crate::app::App::serve) answers one, and
/// [`AppHandle::close`](crate::AppHandle::close) and `App<Connected>::close` take one. The first trigger's
/// signal is the one [`BeforeApplicationShutdown`](crate::BeforeApplicationShutdown) and
/// [`OnApplicationShutdown`](crate::OnApplicationShutdown) receive and the one
/// [`Shutdown::signal`](crate::Shutdown) reports, so a `close` caller whose own signal lost learns
/// what ended the app. A transport whose `serve` ends while the app runs triggers the shutdown
/// under a signal naming that transport.
///
/// ```
/// use ulo::Signal;
///
/// let done = Signal::new("done");
/// assert_eq!(done.name(), "done");
/// assert_eq!(done.to_string(), "done");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Signal {
    name: Cow<'static, str>,
}

impl Signal {
    /// A signal named `name`: a `&'static str` is held without allocating, a `String` as given.
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Signal { name: name.into() }
    }

    /// The name, as `Display` writes it.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}
