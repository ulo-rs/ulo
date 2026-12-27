use @@classify@@::Classify;

/// What can go wrong in the @@snake@@ feature, and the kind each is answered as on every transport.
#[derive(Debug, Classify, thiserror::Error)]
pub enum @@pascal@@Error {
    #[classify(not_found)]
    #[error("no @@words@@ {0}")]
    NotFound(u64),
}
