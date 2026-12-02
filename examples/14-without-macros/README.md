# 14 without macros

The macros expand to calls on the value API. This example writes example 06's providers, controller and modules by hand: `impl Construct` for each provider and for the controller, whose `dependencies` marks it with `d.mark::<Self>()`, `impl Controller` as its mark and `impl Handlers` whose `mount` registers the `GET /` route with an `ulo_http::HttpHandler`, and `impl Module` with `ModuleDef` for each module.

A handler written by hand declares what its call reads from the container on its `HandlerSpec`, as the attribute does for each parameter: `PeekController`'s `GET /peek` reads `PasswordHasher` and declares it with `reads.param::<Dep<PasswordHasher>>("hasher")`, so `wire()` refuses the read where the module cannot see the binding. A read left undeclared wires, and fails at the first call that makes it. What else the attributes check that a hand-written handler gives up is listed on `ulo::HandlerSpec` and on each transport's handler value.

```bash
cargo run -p ex-14-without-macros
```

Read first:

- `src/lib.rs`: the hand-written `Construct` impls, the controllers' `mount`s and the modules.
- `tests/same_answers.rs`: one assertion body run against 06 and this example: the same answer through a `ModuleRef`, the same reply to `GET /` with the same handler reported for it, and the same wiring refusal for a read of the unexported binding, by a provider's field and by a handler's parameter.
- `tests/binary.rs`: runs the compiled binary to its end and checks what it prints.

Next: Part B starts with 15 (HTTP requests).
