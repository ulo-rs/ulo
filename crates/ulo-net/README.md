# ulo-net

Where Ulo's servers listen, and their TLS: addresses, sockets handed over by systemd or
`ulo dev --listen`, and certificates loaded with rustls. An application meets it through a server's
builder, and names it to set up TLS.

## Install

```toml
[dependencies]
ulo = "=0.1.0-alpha.6"
ulo-http = "=0.1.0-alpha.6"
ulo-http-hyper = "=0.1.0-alpha.6"
ulo-net = "=0.1.0-alpha.6"
ulo-runtime-tokio = "=0.1.0-alpha.6"
```

Each `ulo` crate is pinned with `=`, since a caret on a pre-release also takes a later alpha, which
may break this one.

## First run

Make a certificate for `127.0.0.1`:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj /CN=localhost \
  -addext subjectAltName=IP:127.0.0.1 -keyout key.pem -out cert.pem
```

`src/main.rs` serves HTTPS:

```rust,no_run
use ulo::{controller, handlers, module};
use ulo_net::Tls;

#[controller]
struct HelloController;

#[handlers]
impl HelloController {
    #[ulo_http::get("/hello")]
    fn hello(&self) -> &'static str {
        "Hello from ulo!"
    }
}

#[module(controllers = [HelloController])]
struct AppModule;

fn main() -> Result<(), ulo::BoxError> {
    let server = ulo_http_hyper::Server::new("127.0.0.1:3000").tls(Tls::from_pem_files("cert.pem", "key.pem"));
    ulo_runtime_tokio::run(AppModule, server)?;
    Ok(())
}
```

`cargo run`, then:

```bash
curl --cacert cert.pem https://127.0.0.1:3000/hello
```

The answer is `Hello from ulo!`.

## Will it work for me

- **Rust 1.88** or later. No Cargo features.
- TCP on IPv4 and IPv6. No Unix domain sockets.
- Sockets from systemd or `ulo dev --listen` are used on Unix only.
- A bad address or certificate fails the startup before any port is opened.

## Where to go next

- [API docs](https://docs.rs/ulo-net): endpoints, inherited sockets and TLS on both sides.
- [Example 20](https://github.com/ulo-rs/ulo/tree/master/examples/20-http-tls): HTTPS, with its tests.
- [Example 40](https://github.com/ulo-rs/ulo/tree/master/examples/40-socket-activation): a socket handed to the application.
- [The guide](https://ulo-rs.vercel.app/) and the
  [changelog](https://github.com/ulo-rs/ulo/blob/master/CHANGELOG.md).

## License

MIT or Apache-2.0, at your option. See [LICENSE-MIT](https://github.com/ulo-rs/ulo/blob/master/LICENSE-MIT) and
[LICENSE-APACHE](https://github.com/ulo-rs/ulo/blob/master/LICENSE-APACHE).
