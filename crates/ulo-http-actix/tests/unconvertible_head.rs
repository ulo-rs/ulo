//! A request whose head does not convert to `http` 1's types is answered with the app's 400
//! problem document, not actix's empty 400. Over h2c, `h2` 0.3 takes a `:path` with no leading
//! slash that `http` 1 refuses, which reaches the fallback service. The request is written as raw
//! HTTP/2 frames: a client library builds `:path` from a URI and always writes the slash.
//!
//! ```text
//! cargo test -p ulo-http-actix --features conformance-http2 --test unconvertible_head
//! ```

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use ulo::{App, Module, ModuleDef, ModuleIdentity, controller, handlers};
use ulo_http_conformance::{Host, Mode};
use ulo_runtime_tokio::Tokio;

mod common;

#[controller]
struct Api;

#[handlers]
impl Api {
    #[ulo_http::get("/ok")]
    fn ok(&self) -> &'static str {
        "ok"
    }
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        m.controller::<Api>();
    }
}

const DATA: u8 = 0;
const HEADERS: u8 = 1;
const SETTINGS: u8 = 4;
const END_STREAM: u8 = 0x1;
const ACK: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;

fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).expect("a small frame").to_be_bytes();
    let mut out = vec![len[1], len[2], len[3], kind, flags];
    out.extend_from_slice(&stream.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// A header block of HPACK literals without indexing, every name and value written raw.
fn literals(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut block = Vec::new();
    for (name, value) in fields {
        block.push(0x00);
        block.push(u8::try_from(name.len()).expect("a short name"));
        block.extend_from_slice(name.as_bytes());
        block.push(u8::try_from(value.len()).expect("a short value"));
        block.extend_from_slice(value.as_bytes());
    }
    block
}

/// `:status` from a response header block, when the encoder wrote it as an indexed field of the
/// HPACK static table, as `h2` does for every status the table holds.
fn status(block: &[u8]) -> Option<u16> {
    let index = block.iter().find(|byte| *byte & 0xE0 != 0x20).filter(|byte| *byte & 0x80 != 0)? & 0x7F;
    [(8, 200), (9, 204), (10, 206), (11, 304), (12, 400), (13, 404), (14, 500)]
        .iter()
        .find(|(at, _)| *at == index)
        .map(|(_, status)| *status)
}

/// The payload of a `HEADERS` or `DATA` frame without its padding and priority fields.
fn unpadded(kind: u8, flags: u8, payload: &[u8]) -> &[u8] {
    let (start, pad) = if flags & PADDED != 0 { (1, usize::from(payload[0])) } else { (0, 0) };
    let start = if kind == HEADERS && flags & PRIORITY != 0 { start + 5 } else { start };
    &payload[start..payload.len() - pad]
}

/// Sends `GET` with `path` as `:path` on stream 1 and answers the response's status and body.
async fn h2_get(addr: &str, path: &str) -> (Option<u16>, String) {
    let mut stream = TcpStream::connect(addr).await.expect("connects");
    let mut out = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
    out.extend(frame(SETTINGS, 0, 0, &[]));
    let block = literals(&[(":method", "GET"), (":scheme", "http"), (":authority", addr), (":path", path)]);
    out.extend(frame(HEADERS, END_STREAM | END_HEADERS, 1, &block));
    stream.write_all(&out).await.expect("writes");
    let (mut code, mut body) = (None, Vec::new());
    let read = async {
        loop {
            let mut head = [0u8; 9];
            if stream.read_exact(&mut head).await.is_err() {
                return;
            }
            let len = usize::from(head[0]) << 16 | usize::from(head[1]) << 8 | usize::from(head[2]);
            let (kind, flags) = (head[3], head[4]);
            let id = u32::from_be_bytes([head[5], head[6], head[7], head[8]]) & 0x7FFF_FFFF;
            let mut payload = vec![0u8; len];
            if stream.read_exact(&mut payload).await.is_err() {
                return;
            }
            if kind == SETTINGS && flags & ACK == 0 {
                let _ = stream.write_all(&frame(SETTINGS, ACK, 0, &[])).await;
            } else if kind == HEADERS && id == 1 {
                code = status(unpadded(kind, flags, &payload));
            } else if kind == DATA && id == 1 {
                body.extend_from_slice(unpadded(kind, flags, &payload));
            }
            if (kind == HEADERS || kind == DATA) && id == 1 && flags & END_STREAM != 0 {
                return;
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(2), read).await;
    (code, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_h2_path_with_no_leading_slash_is_answered_with_the_apps_400() {
    let app = App::builder(Root)
        .runtime(Tokio::current())
        .wire()
        .expect("the app wires")
        .connect()
        .await
        .expect("the app connects");
    let host = common::ActixHost::<true>::start(app, Mode::Fallback).await;
    let addr = host.base_url().trim_start_matches("http://").to_owned();

    assert_eq!(h2_get(&addr, "/ok").await, (Some(200), "ok".to_owned()), "the raw HTTP/2 client reads a plain answer");
    let (code, body) = h2_get(&addr, "a:b:c").await;
    host.stop().await;
    assert_eq!(code, Some(400), "{body}");
    assert!(body.contains("the request head holds a method, target or header that is not valid HTTP"), "{body}");
}
