# 42 feature folders

An application laid out by feature, as `ulo new` writes one. Each feature is a module file beside a folder of its service and handlers. `Infra` is global, so both features read the `Database` it exports without importing it. `OrdersModule` imports `UsersModule` and injects the `UsersService` it exports.

```
src/
  main.rs            runs the server
  lib.rs             the mod lines and `builder()`
  app.rs             the root module: `Infra`, then one import per feature
  infra.rs           the global module
  users.rs           UsersModule
  users/service.rs   UsersService
  users/http.rs      GET /users
  orders.rs          OrdersModule
  orders/service.rs  OrdersService
  orders/http.rs     GET /orders
```

```bash
cargo run -p ex-42-feature-folders
```

The server listens on `PORT` (default 3000).

```bash
curl http://127.0.0.1:3000/orders
# ["compiler for Grace","keyboard for Ada"]
```

`ulo new` declares the modules in `main.rs`. Here `lib.rs` declares them, so the tests can build the application, and `main.rs` only runs it.

Read first:

- `src/users.rs` and `src/orders.rs`: what one feature exports and the other imports.
- `src/infra.rs`: the global module.
- `tests/features.rs`: the request that reaches both features. Removing the export, or `Infra`'s import in `src/app.rs`, fails it at wiring.

Previous: [41 one guard, two transports](../41-one-guard-two-transports).
