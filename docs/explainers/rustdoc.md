# Writing rustdoc and comments

A user reads a doc comment as an editor hover or a docs.rs page, with no source open and no documentation site. The
comment on an item states what that reader needs to use the item correctly.

## The test

Read the rendered comment alone. Can the reader decide whether this is the item they want, call or implement it
correctly, and know what happens when it fails? A "no" names what is missing.

## Public items

Every public item has a doc comment: modules, types, variants, fields, traits, trait methods, associated items,
functions, macros, constants, re-exports that change meaning.

The first line is one sentence that says what the item is or does. Editors and item lists show it alone. A sentence
that only respells the name (`/// The config.` on `Config`) fails.

After it, state each of these that applies:

- when to reach for the item, and what to use instead in the neighbouring case
- who calls it and when, for a trait the user implements
- defaults, units, limits, accepted values, and what zero or an empty value does
- `# Errors`: which conditions produce which variant
- `# Panics`: every reachable panic
- blocking, cancellation (what dropping the future leaves behind), ordering and thread requirements
- the runtime, cargo feature or companion crate the item needs
- rules a macro or the compiler enforces that the signature does not show, such as parameter order

An entry point has a compiling example: a crate root, a macro, a builder, a trait the user implements, an extractor,
anything whose first use is not obvious from its signature. An example that cannot compile as a doctest is `ignore`
or `no_run` under the rule in `scripts/check_doctests.py`. A field or an accessor needs no example.

Link every type, trait, method or macro the text names (`` [`App::run`] ``). A link must resolve under
`RUSTDOCFLAGS="-D warnings"`. An item in a crate that is not a dependency is named in backticks without a link.

## Modules and crate roots

A `//!` comment says what the module is for, which item to start from, how its items fit together, and what lives
elsewhere. A crate root also says what to add to `Cargo.toml`, lists cargo features, and shows a first working use.

## Macros

An attribute or derive is the item a user hovers most and can read the source of least. Its comment lists where it may
be written, every argument with its type and default, the helper attributes it reads, the signature rules it enforces,
what it generates that the user can name, and an example.

## Private items

A private item is documented when a maintainer needs something the code does not say: an invariant, an ordering or
locking constraint, why the obvious alternative is wrong, an external limitation worked around. A comment that narrates
the code or respells a name is deleted. Private items are not documented to fill a quota.

## Tense and history

Describe what is there. No account of earlier designs, of changes, or of the conversation that produced them.

One exception, in internal comments: where a maintainer would plausibly reintroduce a known mistake, say what the
mistake does. State it as a present constraint: `Taking the lock before the await deadlocks the drain: the drain holds
it while it waits for this task.`

## No pointers a reader cannot follow

`///` and `//!` carry no reference to design documents, ledger or finding numbers (`F123`), decision numbers, review
rounds, ADRs or internal plans. If the pointer stood for a fact the caller needs, write the fact. If it records where a
maintainer finds the reasoning, it may remain as a `//` comment.

## Accuracy

Every claim is checked against the code that implements it: defaults against the initialiser, errors against every
return path, panics against every `unwrap`, `expect`, index and assert reachable from the item. A claim that cannot be
confirmed is left out. A wrong sentence in a hover is worse than a missing one.

## Length and register

Say what the reader needs and stop. A simple accessor takes one line. Plain declarative sentences, one claim each; no
`simply`, `just`, `really`, `actually`, `silently`; no "this is important to note"; no `we`. Code tokens in backticks.
