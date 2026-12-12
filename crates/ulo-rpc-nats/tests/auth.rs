//! A NATS server that asks for a login, and one whose account denies a connection its inbox, each
//! in a container of its own: the link logs in with the url's user and password, with a token, an
//! NKey seed and a credentials file through the typed setting, and a server's `close` ends where
//! the account denies it the subscription `close` confirms its last messages with.

#![cfg(feature = "integration")]

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};
use ulo::{App, Module, ModuleDef, ModuleIdentity, Runtime, Secret};
use ulo_rpc::{Link, Pattern};
use ulo_rpc_conformance::relay::reachable;
use ulo_rpc_conformance::{report, startup_failed};
use ulo_rpc_nats::{Nats, NatsAuth};

const PORT: u16 = 4222;

/// Starts `nats-server` with `args`, copying `files` into the container first.
async fn started(args: &[&str], files: &[(&str, &str)]) -> (ContainerAsync<GenericImage>, SocketAddr) {
    let mut request = GenericImage::new("nats", "2.10.14")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::message_on_stderr("Server is ready"))
        .with_cmd(args.iter().map(|arg| (*arg).to_owned()));
    for (path, contents) in files {
        request = request.with_copy_to(*path, contents.as_bytes().to_vec());
    }
    let container = request
        .start()
        .await
        .unwrap_or_else(|error| startup_failed!("the NATS container did not start: {}", report(&error)));
    let port = container.get_host_port_ipv4(PORT).await.unwrap_or_else(|error| startup_failed!("the NATS port is not mapped: {}", report(&error)));
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    reachable(addr, Duration::from_secs(10)).await;
    (container, addr)
}

struct Root;

impl Module for Root {
    fn identity(&self) -> ModuleIdentity {
        ModuleIdentity::of_type::<Self>()
    }

    fn register(&self, m: &mut ModuleDef<'_>) {
        let _ = m;
    }
}

async fn prepared(mut link: Nats) -> Nats {
    let app = App::builder(Root).runtime(ulo_runtime_tokio::Tokio::current()).wire().expect("the app wires").connect().await.expect("the app connects");
    link.prepare(&app.handle()).await.expect("the server's link prepares");
    link
}

fn runtime() -> std::sync::Arc<dyn Runtime> {
    std::sync::Arc::new(ulo_runtime_tokio::Tokio::current())
}

/// The link connects, as a server and as a client, to a server that asks for the login it carries.
async fn logs_in(link: impl Fn() -> Nats) {
    let server = prepared(link()).await;
    let _inbound = tokio::time::timeout(Duration::from_secs(20), server.listen(&[Pattern::from("auth.pattern").into()]))
        .await
        .expect("`listen` did not return within 20 s")
        .unwrap_or_else(|error| panic!("a server's link did not log in: {error}"));
    let client = link();
    let _outbound = tokio::time::timeout(Duration::from_secs(20), client.connect(&runtime()))
        .await
        .expect("`connect` did not return within 20 s")
        .unwrap_or_else(|error| panic!("a client's link did not log in: {error}"));
    client.close().await.expect("the client's link closes");
    server.close().await.expect("the server's link closes");
}

/// A user and password written in the url, percent-encoded where they hold `@`, `:` and `/`, log
/// in; a link with no login does not. Planted break: `Nats::login` ignoring the url.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_written_in_the_url_is_sent_percent_decoded() {
    let (_container, addr) = started(&["--user", "alice", "--pass", "p@ss:w/rd"], &[]).await;
    logs_in(|| Nats::url(format!("nats://alice:p%40ss%3Aw%2Frd@{addr}"))).await;
    let bare = Nats::url(format!("nats://{addr}"));
    let refused = tokio::time::timeout(Duration::from_secs(20), bare.connect(&runtime())).await.expect("`connect` did not return within 20 s");
    assert!(refused.is_err(), "a link with no login connected to a server that asks for one");
}

/// A token in the url and the typed setting each log in.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_logs_in_from_the_url_and_from_the_typed_setting() {
    let (_container, addr) = started(&["--auth", "tok-sentinel"], &[]).await;
    logs_in(|| Nats::url(format!("nats://tok-sentinel@{addr}"))).await;
    logs_in(|| Nats::url(format!("nats://{addr}")).auth(NatsAuth::Token(Secret::new("tok-sentinel".to_owned())))).await;
}

/// The NKey seed and the credentials file below are the public test fixtures of async-nats
/// 0.46 (`tests/configs/nkey.conf`, `jwt.conf` and `TestUser.creds`), signed for one another and
/// without an expiry: the seed's public key is `NKEY_USER`, and the user JWT is that key's,
/// issued by the account `jwt.conf` preloads.
const SEED: &str = "SUACH75SWCM5D2JMJM6EKLR2WDARVGZT4QC6LX3AGHSWOMVAKERABBBRWM";
const NKEY_USER: &str = "UAFHG6FUD2UU4SDFVAFUL5LDFO2XM4WYM76UNXTPJYJK7EEMYRBHT2VE";
const OPERATOR_CONF: &str = "operator: eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJqdGkiOiJVWlhRWjVXR1VGSUY0S0ZKS1dFRUhSTU5PM0RQVUdZMzUyM1QyNk1IQU1KTENDVzVZVjdRIiwiaWF0IjoxNjUxNzkwOTcwLCJpc3MiOiJPQjVYQ0U0NVdFVkYyRjVWWUZOM1Q3NEpJRVpFT1JaVzYzSEJFSVdVWEpHWU9HS0VBSVVLM0FMTSIsIm5hbWUiOiJUZXN0T3BlcmF0b3IiLCJzdWIiOiJPQjVYQ0U0NVdFVkYyRjVWWUZOM1Q3NEpJRVpFT1JaVzYzSEJFSVdVWEpHWU9HS0VBSVVLM0FMTSIsIm5hdHMiOnsic3lzdGVtX2FjY291bnQiOiJBQlJFSk5ZQVNXR1MyQTVFVlhQVlhHR0NPSzJMSlhUN0taTllCQlpBWFVUVUJJMlZTTUFWN0RITiIsInR5cGUiOiJvcGVyYXRvciIsInZlcnNpb24iOjJ9fQ.RN7AkgTATcx9E_ykTQHI0wM3OE8BwKPb3aPj7ojLGiNpjIRP-ehvSiUUkfWPh6rcO709TKspfQgTxcRxLoq5Bg
resolver: MEMORY
resolver_preload: {
  ABREJNYASWGS2A5EVXPVXGGCOK2LJXT7KZNYBBZAXUTUBI2VSMAV7DHN: eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJqdGkiOiI1RDMzSVBJRFJCTUg1VTdWTFlOMlk0VEpTV09aUzJaSTNPMlBMR1dORDdWN0MyQjJDNjZRIiwiaWF0IjoxNjUxNzkwOTcwLCJpc3MiOiJPQjVYQ0U0NVdFVkYyRjVWWUZOM1Q3NEpJRVpFT1JaVzYzSEJFSVdVWEpHWU9HS0VBSVVLM0FMTSIsIm5hbWUiOiJTWVMiLCJzdWIiOiJBQlJFSk5ZQVNXR1MyQTVFVlhQVlhHR0NPSzJMSlhUN0taTllCQlpBWFVUVUJJMlZTTUFWN0RITiIsIm5hdHMiOnsiZXhwb3J0cyI6W3sibmFtZSI6ImFjY291bnQtbW9uaXRvcmluZy1zdHJlYW1zIiwic3ViamVjdCI6IiRTWVMuQUNDT1VOVC4qLlx1MDAzZSIsInR5cGUiOiJzdHJlYW0iLCJhY2NvdW50X3Rva2VuX3Bvc2l0aW9uIjozLCJkZXNjcmlwdGlvbiI6IkFjY291bnQgc3BlY2lmaWMgbW9uaXRvcmluZyBzdHJlYW0iLCJpbmZvX3VybCI6Imh0dHBzOi8vZG9jcy5uYXRzLmlvL25hdHMtc2VydmVyL2NvbmZpZ3VyYXRpb24vc3lzX2FjY291bnRzIn0seyJuYW1lIjoiYWNjb3VudC1tb25pdG9yaW5nLXNlcnZpY2VzIiwic3ViamVjdCI6IiRTWVMuUkVRLkFDQ09VTlQuKi4qIiwidHlwZSI6InNlcnZpY2UiLCJyZXNwb25zZV90eXBlIjoiU3RyZWFtIiwiYWNjb3VudF90b2tlbl9wb3NpdGlvbiI6NCwiZGVzY3JpcHRpb24iOiJSZXF1ZXN0IGFjY291bnQgc3BlY2lmaWMgbW9uaXRvcmluZyBzZXJ2aWNlcyBmb3I6IFNVQlNaLCBDT05OWiwgTEVBRlosIEpTWiBhbmQgSU5GTyIsImluZm9fdXJsIjoiaHR0cHM6Ly9kb2NzLm5hdHMuaW8vbmF0cy1zZXJ2ZXIvY29uZmlndXJhdGlvbi9zeXNfYWNjb3VudHMifV0sImxpbWl0cyI6eyJzdWJzIjotMSwiZGF0YSI6LTEsInBheWxvYWQiOi0xLCJpbXBvcnRzIjotMSwiZXhwb3J0cyI6LTEsIndpbGRjYXJkcyI6dHJ1ZSwiY29ubiI6LTEsImxlYWYiOi0xfSwic2lnbmluZ19rZXlzIjpbIkFDUEpPQ0xZTTJHQzU0Nk1EMzRGVzVPMkRVQTYzTERIV0ZHU0JJSVpTSUZJQjJUWlVGREQ0TlBVIl0sImRlZmF1bHRfcGVybWlzc2lvbnMiOnsicHViIjp7fSwic3ViIjp7fX0sInR5cGUiOiJhY2NvdW50IiwidmVyc2lvbiI6Mn19.I_ybyL7Gm9gTH1IVrulNB596y-YmdYQ9QoyGEez3SviPJNFFD1vkmtl2wpzesUB1zaVYVyAhhN_jsEWElmUnBQ
  ADTQS7ZCFVJNW5726GOYXW5TSCZFNIQSHK2ZGYUBCD5D77OTNLOOKZOZ: eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJqdGkiOiJSWDRVUzZWUURCTFNCSVNaRjRCWFBJREUyMlZRREJWWUsyTkYzUUNBRTdZWkE2NjNOSVBBIiwiaWF0IjoxNjUxNzkwOTc3LCJpc3MiOiJPQjVYQ0U0NVdFVkYyRjVWWUZOM1Q3NEpJRVpFT1JaVzYzSEJFSVdVWEpHWU9HS0VBSVVLM0FMTSIsIm5hbWUiOiJUZXN0QWNjb3VudCIsInN1YiI6IkFEVFFTN1pDRlZKTlc1NzI2R09ZWFc1VFNDWkZOSVFTSEsyWkdZVUJDRDVENzdPVE5MT09LWk9aIiwibmF0cyI6eyJsaW1pdHMiOnsic3VicyI6LTEsImRhdGEiOi0xLCJwYXlsb2FkIjotMSwiaW1wb3J0cyI6LTEsImV4cG9ydHMiOi0xLCJ3aWxkY2FyZHMiOnRydWUsImNvbm4iOi0xLCJsZWFmIjotMX0sImRlZmF1bHRfcGVybWlzc2lvbnMiOnsicHViIjp7fSwic3ViIjp7fX0sInR5cGUiOiJhY2NvdW50IiwidmVyc2lvbiI6Mn19.R_SRlgJhdLFFmG0E_dScqrrKsCmVzTitB8-3HfKbo6gbcqu647O7SPGixH5BXHVZpOaOZJ0gzN36OebU5E5LAw
}
";
const USER_JWT: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJlZDI1NTE5LW5rZXkifQ.eyJqdGkiOiJMN1dBT1hJU0tPSUZNM1QyNEhMQ09ENzJRT1czQkNVWEdETjRKVU1SSUtHTlQ3RzdZVFRRIiwiaWF0IjoxNjUxNzkwOTgyLCJpc3MiOiJBRFRRUzdaQ0ZWSk5XNTcyNkdPWVhXNVRTQ1pGTklRU0hLMlpHWVVCQ0Q1RDc3T1ROTE9PS1pPWiIsIm5hbWUiOiJUZXN0VXNlciIsInN1YiI6IlVBRkhHNkZVRDJVVTRTREZWQUZVTDVMREZPMlhNNFdZTTc2VU5YVFBKWUpLN0VFTVlSQkhUMlZFIiwibmF0cyI6eyJwdWIiOnt9LCJzdWIiOnt9LCJzdWJzIjotMSwiZGF0YSI6LTEsInBheWxvYWQiOi0xLCJ0eXBlIjoidXNlciIsInZlcnNpb24iOjJ9fQ.bp2-Jsy33l4ayF7Ku1MNdJby4WiMKUrG-rSVYGBusAtV3xP4EdCa-zhSNUaBVIL3uYPPCQYCEoM1pCUdOnoJBg";

/// An NKey seed logs in to a server listing its public key. Planted break: `open` sending the
/// seed as a token.
#[tokio::test(flavor = "multi_thread")]
async fn an_nkey_seed_logs_in() {
    let conf = format!("authorization {{ users = [ {{ nkey: {NKEY_USER} }} ] }}\n");
    let (_container, addr) = started(&["-c", "/etc/nats-nkey.conf"], &[("/etc/nats-nkey.conf", conf.as_str())]).await;
    logs_in(|| Nats::url(format!("nats://{addr}")).auth(NatsAuth::Nkey(Secret::new(SEED.to_owned())))).await;
}

/// A credentials file, its user JWT and seed, logs in to a server in operator mode that trusts the
/// JWT's account. Planted break: `open` ignoring the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_credentials_file_logs_in() {
    let (_container, addr) = started(&["-c", "/etc/nats-operator.conf"], &[("/etc/nats-operator.conf", OPERATOR_CONF)]).await;
    let creds = std::env::temp_dir().join(format!("ulo-nats-auth-{}.creds", std::process::id()));
    let contents = format!(
        "-----BEGIN NATS USER JWT-----\n{USER_JWT}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n{SEED}\n------END USER NKEY SEED------\n"
    );
    std::fs::write(&creds, contents).expect("the credentials file is written");
    let _removed = Removed(creds.clone());
    logs_in(move || Nats::url(format!("nats://{addr}")).auth(NatsAuth::CredentialsFile(creds.clone()))).await;
}

/// Removes its file when dropped, a failed assertion's unwind included.
struct Removed(std::path::PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A server whose account denies its connection a subscription to `_INBOX.>` closes in the time
/// the echo's bound allows, not at the app's shutdown cap: the echo `close` waits for never comes.
/// The wait here is the failure bound, not a margin on the fix. Planted break: `shut` awaiting the
/// echo with no bound.
#[tokio::test(flavor = "multi_thread")]
async fn a_close_where_the_account_denies_the_inbox_does_not_wait_for_the_echo() {
    let conf = "authorization { users = [ { user: \"u\", password: \"p\", permissions: { subscribe: { deny: \"_INBOX.>\" } } } ] }\n";
    let (_container, addr) = started(&["-c", "/etc/nats-permissions.conf"], &[("/etc/nats-permissions.conf", conf)]).await;
    let server = prepared(Nats::url(format!("nats://u:p@{addr}"))).await;
    let _inbound = server.listen(&[Pattern::from("perm.pattern").into()]).await.expect("the server's link listens");
    let closed = tokio::time::timeout(Duration::from_secs(60), server.close()).await.expect("`close` was still waiting for the echo after 60 s");
    closed.expect("the server's link closes");
}
