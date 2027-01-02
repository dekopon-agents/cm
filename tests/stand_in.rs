#![allow(clippy::disallowed_methods)]

mod common;

use common::{Reply, StandIn};

#[test]
fn dropping_a_stand_in_releases_only_its_listener() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    fn address(api: &StandIn) -> std::net::SocketAddr {
        api.url.strip_prefix("http://").unwrap().parse().unwrap()
    }

    fn get(api: &StandIn, path: &str) -> TcpStream {
        let mut stream = TcpStream::connect(address(api)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        write!(stream, "GET {path} HTTP/1.1\r\n\r\n").unwrap();
        stream
    }

    fn response(mut stream: TcpStream) -> String {
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    fn released(api: StandIn) {
        let listener = api.listener.clone();
        let history = Arc::downgrade(&api.seen);
        let (done, dropped) = mpsc::channel();
        std::thread::spawn(move || {
            drop(api);
            done.send(()).unwrap();
        });
        dropped.recv_timeout(WAIT).unwrap();
        assert!(
            history.upgrade().is_none(),
            "server still owns the requests"
        );
        assert!(
            listener.upgrade().is_none(),
            "server still owns the listener"
        );
    }

    let other = StandIn::start(|_, _| (200, "other"));
    released(StandIn::start(|_, _| (200, "idle")));

    let api = StandIn::start(|_, _| (200, "ok"));
    let mut partial = TcpStream::connect(address(&api)).unwrap();
    partial.write_all(b"GET /partial").unwrap();
    released(api);
    drop(partial);

    let api = StandIn::start_with(|_, n| match n {
        0 => Reply::Disconnect,
        _ => Reply::Answer(200, "ok"),
    });
    assert!(response(get(&api, "/lost")).is_empty());
    assert!(response(get(&api, "/retry")).ends_with("\r\n\r\nok"));
    assert_eq!(api.requests()[1].path, "/retry");
    released(api);

    for body_only in [false, true] {
        let api = StandIn::start(|_, _| (200, "ok"));
        let release = api.hold_reply(1, |r| r.path == "/held", body_only);
        let mut held = get(&api, "/held");
        if body_only {
            let mut prefix = [0; 12];
            held.read_exact(&mut prefix).unwrap();
            assert_eq!(&prefix, b"HTTP/1.1 200");
        }
        assert!(response(get(&api, "/next")).ends_with("\r\n\r\nok"));
        assert_eq!(api.requests()[0].path, "/held");
        released(api);
        release.send(()).unwrap();
        assert!(response(held).ends_with("\r\n\r\nok"));
    }

    let (alive, exited) = mpsc::channel::<()>();
    let stopped = StandIn::start_with::<String>(move |_, _| {
        let _ = &alive;
        Reply::Stop
    });
    // Take over the accept queue without racing another process to bind the port.
    let replacement = stopped.listener.upgrade().unwrap().try_clone().unwrap();
    assert!(response(get(&stopped, "/stop")).is_empty());
    assert_eq!(
        exited.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    );
    assert!(
        stopped.listener.upgrade().is_none(),
        "stopped server still owns the listener"
    );
    released(stopped);
    replacement.set_nonblocking(true).unwrap();
    assert_eq!(
        replacement.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );

    assert!(response(get(&other, "/other")).ends_with("\r\n\r\nother"));
    assert_eq!(other.requests().len(), 1);
}
