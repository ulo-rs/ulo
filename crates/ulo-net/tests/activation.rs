//! A descriptor inherited through the socket-activation protocol that is not a listening TCP
//! socket fails only the endpoint that names it, and an inherited socket is held by one listener
//! at a time and goes back to the activation table when that listener drops, a failed `bind_all`'s
//! included. The process inheriting the descriptors is the test binary run again as an ignored
//! child test, its name beginning `child_`, `LISTEN_PID` set to its own process ID by the shell it
//! is started through.
#![cfg(unix)]

use std::fs::File;
use std::io::ErrorKind;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::fd::{OwnedFd, RawFd};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

use command_fds::{CommandFdExt, FdMapping};
use ulo_net::{Activation, ActivationError, BindError, BoundListener, Endpoint, ListenerName, bind_all};

const CHILD: &str = "ULO_ACTIVATION_CHILD";

#[test]
#[cfg_attr(miri, ignore = "Miri refuses `socket` and `Command` under isolation")]
fn a_datagram_socket_beside_a_listener_fails_only_the_endpoint_naming_it() {
    let datagram = UdpSocket::bind("127.0.0.1:0").expect("a datagram socket");
    let stream = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("LISTEN_PID=$$ exec \"$0\" \"$@\"")
        .arg(std::env::current_exe().expect("the test binary's path"))
        .args(["--exact", "child_reads_a_mixed_set", "--ignored", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .env("LISTEN_FDS", "2")
        .env("LISTEN_FDNAMES", "datagram:stream")
        .env_remove("LISTEN_PID")
        .env_remove("ULO_DEV")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let datagram: OwnedFd = datagram.into();
    let stream: OwnedFd = stream.into();
    command
        .fd_mappings(vec![
            FdMapping { parent_fd: datagram, child_fd: 3 },
            FdMapping { parent_fd: stream, child_fd: 4 },
        ])
        .expect("two distinct targets");

    let output = command.output().expect("the child runs");
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "the child failed:\n{text}");
    assert!(text.contains("1 passed"), "the child ran no test:\n{text}");
}

/// The child. Without `ULO_ACTIVATION_CHILD` it is an ordinary ignored test that does nothing.
#[test]
#[ignore = "run by the parent test, which hands it descriptors"]
fn child_reads_a_mixed_set() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let activation = Activation::get().expect("one datagram socket among the descriptors does not fail the set");
    let datagram = ListenerName::Named("datagram".into());
    let stream = ListenerName::Named("stream".into());

    assert_eq!(activation.count(&datagram), 0, "the datagram socket counted as a listener");
    assert!(
        matches!(activation.unavailable(&datagram), ActivationError::NotListening { index: 0, endpoint, .. } if endpoint == datagram),
        "prepare's reason for the datagram socket is wrong"
    );
    assert!(
        matches!(activation.take(&datagram), Err(ActivationError::NotListening { index: 0, endpoint, .. }) if endpoint == datagram),
        "taking the datagram socket did not name it"
    );

    assert_eq!(activation.count(&stream), 1);
    let (listener, _hold) = activation.take(&stream).expect("the listener beside it is served");
    listener.local_addr().expect("an adopted listener");
}

/// The test binary run again as `child`, `fds` placed at 3 on, under `LISTEN_FDNAMES` `names`,
/// with `ports` for it to compare the adopted listeners with.
fn run_child(child: &str, fds: Vec<OwnedFd>, names: &str, ports: &[u16]) {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("LISTEN_PID=$$ exec \"$0\" \"$@\"")
        .arg(std::env::current_exe().expect("the test binary's path"))
        .args(["--exact", child, "--ignored", "--nocapture", "--test-threads=1"])
        .env(CHILD, ports.iter().map(u16::to_string).collect::<Vec<_>>().join(":"))
        .env("LISTEN_FDS", fds.len().to_string())
        .env("LISTEN_FDNAMES", names)
        .env_remove("LISTEN_PID")
        .env_remove("ULO_DEV")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mappings = fds.into_iter().zip(3..).map(|(parent_fd, child_fd)| FdMapping { parent_fd, child_fd }).collect();
    command.fd_mappings(mappings).expect("distinct targets");
    let output = command.output().expect("the child runs");
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    assert!(output.status.success(), "the child failed:\n{text}");
    assert!(text.contains("1 passed"), "the child ran no test:\n{text}");
}

/// Whether descriptor `fd` is open in this process.
fn open(fd: RawFd) -> bool {
    std::fs::metadata(format!("/dev/fd/{fd}")).is_ok()
}

/// Which of `fds` a process this one spawns finds open: none, when each carries `FD_CLOEXEC`.
fn inherited_by_a_subprocess(fds: &[RawFd]) -> String {
    let list = fds.iter().map(RawFd::to_string).collect::<Vec<_>>().join(" ");
    let output = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("for fd in {list}; do [ -e /dev/fd/$fd ] && printf '%s ' $fd; done; true"))
        .output()
        .expect("the subprocess runs");
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
#[cfg_attr(miri, ignore = "Miri refuses `socket` and `Command` under isolation")]
fn every_kind_of_descriptor_that_is_not_a_listener_is_refused_by_index_and_left_open() {
    let dir = std::env::temp_dir().join(format!("ulo-activation-kinds-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a directory");
    let first = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let (read, _write) = std::io::pipe().expect("a pipe");
    let datagram = UdpSocket::bind("127.0.0.1:0").expect("a datagram socket");
    let unix = UnixListener::bind(dir.join("listening.sock")).expect("a Unix listener");
    let file = File::create(dir.join("plain")).expect("a file");
    let middle = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let last = TcpListener::bind("[::1]:0").expect("an IPv6 listener");
    let ports = [&first, &middle, &last].map(|listener| listener.local_addr().expect("its address").port());
    let fds = vec![first.into(), read.into(), datagram.into(), unix.into(), file.into(), middle.into(), last.into()];

    run_child("child_reads_every_kind", fds, "web:pipe:datagram:unix:file:admin:web", &ports);
    std::fs::remove_dir_all(&dir).expect("the directory goes");
}

/// The child of the test above: descriptors 3 to 9 a listener, a pipe, a datagram socket, a
/// listening Unix socket, a file, a listener, and an IPv6 listener named as the first is.
#[test]
#[ignore = "run by the parent test, which hands it descriptors"]
fn child_reads_every_kind() {
    let Ok(ports) = std::env::var(CHILD) else { return };
    let ports: Vec<u16> = ports.split(':').map(|port| port.parse().expect("a port")).collect();
    let activation = Activation::get().expect("descriptors that are not listeners do not fail the set");
    let range: Vec<RawFd> = (3..10).collect();
    for &fd in &range {
        assert!(open(fd), "descriptor {fd} is closed after `get`");
    }
    assert_eq!(inherited_by_a_subprocess(&range), "", "descriptors a subprocess inherits");

    for (name, index) in [("pipe", 1), ("datagram", 2), ("unix", 3), ("file", 4)] {
        let named = ListenerName::Named(name.into());
        assert_eq!(activation.count(&named), 0, "`{name}` counted as a listener");
        let reason = activation.unavailable(&named);
        assert!(matches!(&reason, ActivationError::NotListening { index: at, endpoint, .. } if *at == index && *endpoint == named), "`{name}`: {reason:?}");
        assert_eq!(reason.to_string(), format!("endpoint `{name}`: inherited descriptor #{index} is not a listening TCP socket"));
        let by_index = ListenerName::Index(index);
        let reason = activation.unavailable(&by_index);
        assert!(matches!(&reason, ActivationError::NotListening { index: at, endpoint, .. } if *at == index && *endpoint == by_index), "#{index}: {reason:?}");
        assert_eq!(reason.to_string(), format!("endpoint #{index}: inherited descriptor #{index} is not a listening TCP socket"));
    }
    let absent = activation.unavailable(&ListenerName::Named("absent".into()));
    assert!(matches!(absent, ActivationError::Missing(_)), "{absent:?}");

    let web = ListenerName::Named("web".into());
    let port = |listener: &TcpListener| listener.local_addr().expect("an adopted listener").port();
    let first = activation.take(&web).expect("the first `web`");
    let second = activation.take(&web).expect("the second `web`");
    assert_eq!((port(&first.0), port(&second.0)), (ports[0], ports[2]), "`web` answers for #0, then #6");
    assert_eq!((first.1.inherited(), second.1.inherited()), (Some(0), Some(6)));
    let reason = activation.take(&web).expect_err("both `web` sockets are held");
    assert!(matches!(reason, ActivationError::Missing(_)), "{reason:?}");
    let admin = activation.take(&ListenerName::Index(5)).expect("#5, the listener between the others");
    assert_eq!(port(&admin.0), ports[1]);
    let _client = TcpStream::connect(("127.0.0.1", ports[1])).expect("the adopted listener accepts");
    admin.0.set_nonblocking(false).expect("blocking");
    admin.0.accept().expect("the connection");

    drop((first, second, admin));
    for fd in [3, 8, 9] {
        assert!(open(fd), "inherited descriptor {fd} was closed when its listener dropped");
    }
    for fd in [4, 5, 6, 7] {
        assert!(open(fd), "descriptor {fd}, never adopted, was closed");
    }
    assert_eq!(activation.count(&web), 2, "the dropped listeners' sockets are back in the table");
}

#[test]
#[cfg_attr(miri, ignore = "Miri refuses `socket` and `Command` under isolation")]
fn a_failed_bind_all_puts_the_inherited_sockets_back_for_a_retry() {
    let first = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let second = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let ports = [&first, &second].map(|listener| listener.local_addr().expect("its address").port());
    run_child("child_retries_bind_all", vec![first.into(), second.into()], "web:web", &ports);
}

/// The child of the test above: descriptors 3 and 4 two listeners both named `web`.
#[test]
#[ignore = "run by the parent test, which hands it descriptors"]
fn child_retries_bind_all() {
    let Ok(ports) = std::env::var(CHILD) else { return };
    let ports: Vec<u16> = ports.split(':').map(|port| port.parse().expect("a port")).collect();
    let held = TcpListener::bind("127.0.0.1:0").expect("a listener holding its address");
    let web = Endpoint::inherited("web");
    let taken = Endpoint::Addr(held.local_addr().expect("its address"));

    let refused = bind_all(&[web.clone(), web.clone(), taken]).err().expect("the held address fails the set");
    assert!(matches!(&refused, BindError::Io { source, .. } if source.kind() == ErrorKind::AddrInUse), "{refused:?}");
    for fd in [3, 4] {
        assert!(open(fd), "inherited descriptor {fd} was closed by the failed `bind_all`");
    }

    let bound = bind_all(&[web.clone(), web]).expect("the retry finds both inherited sockets");
    let bound: Vec<u16> = bound.iter().map(|listener| listener.local_addr().port()).collect();
    assert_eq!(bound, ports, "the retry hands the sockets out in their inherited order");
}

#[test]
#[cfg_attr(miri, ignore = "Miri refuses `socket` and `Command` under isolation")]
fn an_inherited_socket_is_bound_again_once_its_listener_drops() {
    let web = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = web.local_addr().expect("its address").port();
    run_child("child_binds_a_dropped_listener_s_socket_again", vec![web.into()], "web", &[port]);
}

/// The child of the test above: descriptor 3 a listener named `web`. A connection made while no
/// listener holds the socket waits in its backlog and is accepted by the next one, which shows the
/// two listeners serve one socket.
#[test]
#[ignore = "run by the parent test, which hands it descriptors"]
fn child_binds_a_dropped_listener_s_socket_again() {
    let Ok(port) = std::env::var(CHILD) else { return };
    let port: u16 = port.parse().expect("a port");
    let web = Endpoint::inherited("web");

    let first = BoundListener::bind(&web).expect("the inherited socket");
    assert_eq!(first.local_addr().port(), port);
    drop(first);
    assert!(open(3), "the inherited descriptor was closed with its listener");
    let _waiting = TcpStream::connect(("127.0.0.1", port)).expect("the socket keeps its backlog between listeners");

    let second = BoundListener::bind(&web).expect("the socket of the dropped listener");
    assert_eq!(second.local_addr().port(), port);
    let (socket, hold) = second.into_std();
    socket.set_nonblocking(false).expect("blocking");
    socket.accept().expect("the connection made between the two listeners");

    // An adopted listener gives the socket back with its hold, not with the descriptor.
    drop(socket);
    drop(hold);
    let (third, _hold) = BoundListener::bind(&web).expect("the socket of the dropped hold").into_std();
    assert_eq!(third.local_addr().expect("its address").port(), port);
}

#[test]
#[cfg_attr(miri, ignore = "Miri refuses `socket` and `Command` under isolation")]
fn an_inherited_socket_is_refused_to_a_second_listener_while_one_holds_it() {
    let web = TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = web.local_addr().expect("its address").port();
    run_child("child_refuses_a_second_holder", vec![web.into()], "web", &[port]);
}

/// The child of the test above: descriptor 3 a listener named `web`.
#[test]
#[ignore = "run by the parent test, which hands it descriptors"]
fn child_refuses_a_second_holder() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let web = Endpoint::inherited("web");
    let name = ListenerName::Named("web".into());
    let activation = Activation::get().expect("one listener");
    let refused = |why: &str| {
        let refused = BoundListener::bind(&web).err().unwrap_or_else(|| panic!("a second listener bound the socket {why}"));
        assert!(matches!(&refused, BindError::Activation(ActivationError::Missing(_))), "{why}: {refused:?}");
        assert_eq!(activation.count(&name), 0, "{why}: the held socket is counted as free");
    };

    let first = BoundListener::bind(&web).expect("the inherited socket");
    refused("while a bound listener holds it");
    let refused_set = bind_all(std::slice::from_ref(&web)).err().expect("`bind_all` takes no socket a listener holds");
    assert!(matches!(&refused_set, BindError::Activation(ActivationError::Missing(_))), "{refused_set:?}");

    let (socket, hold) = first.into_std();
    refused("while an adopted listener holds it");
    drop(socket);
    refused("while the adopted listener's hold is alive");
    drop(hold);
    assert_eq!(activation.count(&name), 1, "the dropped hold returned the socket");
}
