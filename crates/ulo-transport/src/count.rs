//! [`Count`], the value of a server setting that bounds a number of things.

/// A count a server setting bounds, where "the default" and "no limit" are distinct answers. Each
/// setting taking one documents what its `Default` is.
///
/// A server refuses `Max(0)` on a setting where it would refuse everything the setting governs,
/// through [`prepare::zero_count`](crate::prepare::zero_count).
///
/// ```
/// use ulo_transport::Count;
///
/// assert_eq!(Count::Default.max_inflight(), Some(1024));
/// assert_eq!(Count::Max(8).max_inflight(), Some(8));
/// assert_eq!(Count::Unlimited.max_inflight(), None);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Count {
    /// The setting's own default, which may itself be a limit or none.
    #[default]
    Default,
    /// At most this many.
    Max(u32),
    /// No limit.
    Unlimited,
}

impl Count {
    /// What `Count::Default` means for every transport's server-wide `max_inflight`: HTTP's,
    /// RPC's, gRPC's, and a WebSocket server's `server_max_inflight` across its connections.
    pub const DEFAULT_MAX_INFLIGHT: u32 = 1024;

    /// This count read as a `max_inflight`: [`DEFAULT_MAX_INFLIGHT`](Self::DEFAULT_MAX_INFLIGHT)
    /// for `Default`, `n` for `Max(n)`, and `None`, no bound, for `Unlimited`.
    pub fn max_inflight(self) -> Option<usize> {
        let calls = match self {
            Count::Default => Count::DEFAULT_MAX_INFLIGHT,
            Count::Max(calls) => calls,
            Count::Unlimited => return None,
        };
        Some(usize::try_from(calls).unwrap_or(usize::MAX))
    }
}
