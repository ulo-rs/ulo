// A `#[controller]` type with no `#[handlers]` impl and no `Handlers` impl written by hand, listed
// under a module's `controllers`. Decisions 28 and 75: registering a controller with nothing to
// mount is the mistake, so the entry is refused, not the attribute.
// Refused at: the `controllers` entry, naming the missing `#[handlers]` impl.
use ulo::{controller, module};

#[controller]
struct Checkout;

#[module(controllers = [Checkout])]
struct Shop;

fn main() {}
