use ulo::module;

/// Groups what belongs together. List its parts in the attribute,
/// `#[module(imports = [..], providers = [..], controllers = [..], exports = [..])]`; another
/// module imports it by naming `@@pascal@@Module` in its own `imports`, or `m.import(@@pascal@@Module)`.
#[module]
pub struct @@pascal@@Module;
