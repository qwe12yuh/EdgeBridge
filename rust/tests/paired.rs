// SPDX-License-Identifier: MIT

use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::thread;

use edgebridge_core::input::{Button, Edge, Input, Key, LocalAction, Receiver, Router, Screen};
use edgebridge_core::paired::{self, Identity};
use edgebridge_core::wire::Frame;
use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};

fn identity() -> Identity {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    Identity {
        certificate: generated.cert.der().clone(),
        private_key: PrivatePkcs8KeyDer::from(generated.signing_key.serialize_der()).into(),
    }
}

#[test]
fn paired_tcp_routes_clicks_and_keys_then_returns_to_the_host() {
    let host = identity();
    let target = identity();
    let target_pin = target.certificate.clone();
    let host_pin = host.certificate.clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let talk_to_target = thread::spawn(move || {
        let target_socket = listener.accept().unwrap().0;
        let mut link = paired::accept(target_socket, target, host_pin).unwrap();
        let mut receiver = Receiver::default();
        let Some(Frame::Offer { lease, position }) = link.receive().unwrap() else {
            panic!("expected offer");
        };
        let bounds = Screen::new(2560, 1440).unwrap();
        assert_eq!(bounds.entry(Edge::Left, position).0, 0);
        assert!(receiver.enter(lease));
        link.send(&Frame::Accepted { lease }).unwrap();
        let mut observed = Vec::new();
        for _ in 0..4 {
            let Some(Frame::Input { lease, input }) = link.receive().unwrap() else {
                panic!("expected input");
            };
            observed.push(receiver.apply(lease, input).unwrap());
        }
        assert!(receiver.is_idle(lease));
        link.send(&Frame::Return {
            lease,
            position,
            clipboard: None,
        })
        .unwrap();
        assert_eq!(link.receive().unwrap(), Some(Frame::Returned { lease }));
        assert_eq!(receiver.leave(lease), Some(Vec::new()));
        observed
    });

    let host_socket = TcpStream::connect(address).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut link = paired::connect(host_socket, host, target_pin, name).unwrap();
    let mut router = Router::new(Screen::new(1920, 1080).unwrap(), Edge::Right);
    let point = (1919, 540);
    let LocalAction::Offer { lease, position } =
        router.capture(Input::Move { dx: 4, dy: 0 }, point)
    else {
        panic!("expected crossing");
    };
    link.send(&Frame::Offer { lease, position }).unwrap();
    assert_eq!(link.receive().unwrap(), Some(Frame::Accepted { lease }));
    assert!(router.acknowledge(lease));
    let inputs = [
        Input::Button {
            button: Button::Right,
            down: true,
        },
        Input::Button {
            button: Button::Right,
            down: false,
        },
        Input::Key {
            key: Key(4),
            down: true,
        },
        Input::Key {
            key: Key(4),
            down: false,
        },
    ];
    for input in inputs {
        assert_eq!(
            router.capture(input, point),
            LocalAction::Forward { lease, input }
        );
        link.send(&Frame::Input { lease, input }).unwrap();
    }
    assert_eq!(
        link.receive().unwrap(),
        Some(Frame::Return {
            lease,
            position,
            clipboard: None
        })
    );
    assert!(router.return_to_host(lease));
    link.send(&Frame::Returned { lease }).unwrap();
    assert_eq!(talk_to_target.join().unwrap(), inputs);
}

#[test]
fn paired_tcp_refuses_a_different_target_certificate() {
    let host = identity();
    let target = identity();
    let host_pin = host.certificate.clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let join = thread::spawn(move || {
        let socket = listener.accept().unwrap().0;
        assert!(paired::accept(socket, target, host_pin).is_err());
    });
    let socket = TcpStream::connect(address).unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    assert!(paired::connect(socket, host, identity().certificate, name).is_err());
    join.join().unwrap();
}

#[test]
fn native_relay_keeps_clicks_clipboard_and_bidirectional_drag_handoffs_ordered() {
    use std::io;
    use std::sync::{Arc, Mutex, mpsc};

    use edgebridge_core::clipboard::Clipboard;
    use edgebridge_core::drag_route::{Command, NativeAction, Route};
    use edgebridge_core::relay::{self, Capture, Destination};

    #[derive(Clone, Default)]
    struct TestClipboard(Arc<Mutex<Option<String>>>);
    impl Clipboard for TestClipboard {
        fn read(&mut self) -> Option<String> {
            self.0.lock().unwrap().clone()
        }

        fn write(&mut self, text: String) {
            *self.0.lock().unwrap() = Some(text);
        }
    }

    struct Desktop {
        point: (i32, i32),
        observed: mpsc::Sender<Option<Input>>,
    }
    impl Destination for Desktop {
        fn cursor(&mut self) -> io::Result<(i32, i32)> {
            Ok(self.point)
        }
        fn place(&mut self, x: i32, y: i32) -> io::Result<()> {
            self.point = (x, y);
            self.observed.send(None).unwrap();
            Ok(())
        }
        fn apply(&mut self, input: Input) -> io::Result<()> {
            if let Input::Move { dx, dy } = input {
                self.point = ((self.point.0 + dx).clamp(0, 2559), self.point.1 + dy);
            }
            self.observed.send(Some(input)).unwrap();
            Ok(())
        }
    }

    let host = identity();
    let target = identity();
    let target_pin = target.certificate.clone();
    let host_pin = host.certificate.clone();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let (event_tx, events) = mpsc::channel();
    let (home_tx, home) = mpsc::channel();
    let mut host_clipboard = TestClipboard::default();
    host_clipboard.write("Mac 到 Windows".into());
    let mut target_clipboard = TestClipboard::default();
    let mut sender_clipboard = host_clipboard.clone();
    let mut receiver_clipboard = target_clipboard.clone();
    let target_thread = thread::spawn(move || {
        let incoming = listener.accept().unwrap().0;
        let link = paired::accept(incoming, target, host_pin).unwrap();
        let mut desktop = Desktop {
            point: (500, 500),
            observed: event_tx,
        };
        relay::target(
            link,
            &mut desktop,
            Screen::new(2560, 1440).unwrap(),
            None,
            &mut receiver_clipboard,
        )
    });

    let source = Screen::new(1920, 1080).unwrap();
    let (capture, commands) = Capture::new(source, Edge::Right);
    let route = Arc::new(Mutex::new(Route::new(
        "Mac".into(),
        "Win".into(),
        Edge::Right,
        source,
    )));
    let capture = Arc::new(capture.attach_drag(Arc::clone(&route), || 1_000));
    let owner = Arc::clone(&capture);
    let source_thread = thread::spawn(move || {
        let socket = TcpStream::connect(address).unwrap();
        let link = paired::connect(
            socket,
            host,
            target_pin,
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        relay::host(
            link,
            &owner,
            commands,
            source,
            Edge::Right,
            move |x, y| {
                home_tx.send((x, y)).unwrap();
                Ok(())
            },
            &mut sender_clipboard,
        )
        .unwrap();
    });

    let point = (1919, 540);
    let timeout = std::time::Duration::from_secs(4);
    assert!(!capture.on_input(Input::Move { dx: 2, dy: 0 }, point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), None);
    assert_eq!(target_clipboard.read().as_deref(), Some("Mac 到 Windows"));
    target_clipboard.write("Windows 回到 Mac".into());
    let click = [
        Input::Button {
            button: Button::Right,
            down: true,
        },
        Input::Button {
            button: Button::Right,
            down: false,
        },
    ];
    for event in click {
        assert!(capture.on_input(event, point));
        assert_eq!(events.recv_timeout(timeout).unwrap(), Some(event));
    }
    let towards_edge = Input::Move { dx: -2, dy: 0 };
    assert!(capture.on_input(towards_edge, point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(towards_edge));
    assert!(capture.on_input(towards_edge, point));
    let home_at = home.recv_timeout(timeout).unwrap();
    assert_eq!(home_at.0, 1918);
    assert!((538..=540).contains(&home_at.1));
    assert!(!capture.on_input(click[0], home_at));
    assert!(!capture.on_input(click[1], home_at));

    // A native file drag keeps the pointer on Windows even at its return
    // edge until the real left up. Its buttons are owned by the native OLE loop.
    let identity = "c5e925e5-1bcd-4ff1-82aa-7c56c6a5d1c1".to_owned();
    let left_down = Input::Button {
        button: Button::Left,
        down: true,
    };
    let left_up = Input::Button {
        button: Button::Left,
        down: false,
    };
    let away = Input::Move { dx: 8, dy: 0 };
    let drain = || route.lock().unwrap().drain().collect::<Vec<_>>();
    {
        let mut state = route.lock().unwrap();
        state.set_destination_available(true);
        state.command(Command::Heartbeat, 1_000);
        state.command(Command::SourceHelper { pid: 63 }, 1_000);
    }
    assert!(!capture.on_input(left_down, home_at));
    assert!(!capture.on_input(away, point));
    route.lock().unwrap().tick(1_000);
    assert_eq!(drain()[0]["event"], "candidate");
    {
        let mut state = route.lock().unwrap();
        state.command(
            Command::Prepare {
                id: identity.clone(),
                source: "Mac".into(),
                target: "Win".into(),
                edge: "right".into(),
                observed_generation: 1,
                observed_uptime_ms: 1_000.0,
            },
            1_000,
        );
        state.command(
            Command::Ready {
                id: identity.clone(),
                generation: 1,
            },
            1_000,
        );
    }
    assert_eq!(drain()[0]["event"], "prepared");
    assert!(!capture.on_input(away, point));
    route.lock().unwrap().tick(1_000);
    assert_eq!(drain()[0]["event"], "commit");
    let request = {
        let mut state = route.lock().unwrap();
        assert!(state.allow_source_release(1, 63, point.0, 1_000));
        state
            .command(
                Command::SourceAccepted {
                    id: identity.clone(),
                    generation: 1,
                    commit_token: None,
                },
                1_000,
            )
            .unwrap()
    };
    capture.switch_file_drag(request);
    assert_eq!(events.recv_timeout(timeout).unwrap(), None);
    let deadline = std::time::Instant::now() + timeout;
    while !drain().iter().any(|event| event["event"] == "entered") {
        assert!(
            std::time::Instant::now() < deadline,
            "drag lease did not activate"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(capture.on_input(towards_edge, point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(towards_edge));
    assert!(capture.on_input(towards_edge, point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(towards_edge));
    assert!(home.try_recv().is_err());
    assert!(capture.on_input(left_up, point));
    assert_eq!(drain()[0]["event"], "ended");
    assert!(capture.on_input(click[0], point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(click[0]));
    assert!(capture.on_input(click[1], point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(click[1]));
    assert!(capture.on_input(towards_edge, point));
    assert_eq!(home.recv_timeout(timeout).unwrap().0, 1918);
    route.lock().unwrap().command(
        Command::Finish {
            id: identity,
            generation: 1,
        },
        1_000,
    );
    drain();

    // Re-enter Windows normally, start a different physical press there, and
    // let its native source release the file before returning mouse control.
    assert!(!capture.on_input(away, point));
    assert_eq!(events.recv_timeout(timeout).unwrap(), None);
    let number = -713;
    let held_at = 1_000_000_000;
    assert_eq!(
        capture.on_hid(left_down, point, Some(number), held_at),
        NativeAction::Suppress
    );
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(left_down));
    let pull_left = Input::Move { dx: -9, dy: 0 };
    let wait_for = |kind: &str| {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            route.lock().unwrap().tick(1_000);
            if let Some(event) = drain().into_iter().find(|event| event["event"] == kind) {
                break event;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing route event {kind}"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    };
    assert_eq!(
        capture.on_hid(pull_left, point, Some(number), held_at),
        NativeAction::Suppress
    );
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(pull_left));
    let candidate = wait_for("candidate");
    assert_eq!(candidate["source"], "Win");
    assert_eq!(candidate["edge"], "left");
    let identity = "01000002-1bcd-4ff1-82aa-7c56c6a5d1c1".to_owned();
    let command = |command| route.lock().unwrap().command(command, 1_000);
    command(Command::Prepare {
        id: identity.clone(),
        source: "Win".into(),
        target: "Mac".into(),
        edge: "left".into(),
        observed_generation: 2,
        observed_uptime_ms: 1000.0,
    });
    wait_for("prepared");
    command(Command::Ready {
        id: identity.clone(),
        generation: 2,
    });
    assert_eq!(
        capture.on_hid(pull_left, point, Some(number), held_at),
        NativeAction::Suppress
    );
    assert_eq!(events.recv_timeout(timeout).unwrap(), Some(pull_left));
    let token = wait_for("commit")["commitToken"]
        .as_str()
        .unwrap()
        .to_owned();
    let request = command(Command::SourceAccepted {
        id: identity.clone(),
        generation: 2,
        commit_token: Some(token),
    })
    .unwrap();
    capture.switch_file_drag(request);
    let home_at = home.recv_timeout(timeout).unwrap();
    assert_eq!(wait_for("entered")["physicalDownEventNumber"], number);
    assert!(
        events.try_recv().is_err(),
        "the source must not receive a duplicate left up"
    );
    assert_eq!(
        capture.on_hid(pull_left, home_at, Some(number), held_at),
        NativeAction::Hover
    );
    command(Command::DestinationStart {
        id: identity.clone(),
        generation: 2,
        pid: 63,
        window: 91,
        physical_down_event_number: number,
    });
    let permit = wait_for("destination-start-permitted");
    let tag = u64::from_str_radix(permit["nonce"].as_str().unwrap(), 16).unwrap();
    {
        let mut state = route.lock().unwrap();
        assert!(state.admit_destination(tag, 63, number, 1000));
        assert!(state.verify_destination(tag, 63, 63, 91, 1000));
    }
    command(Command::TargetStarted {
        id: identity.clone(),
        generation: 2,
    });
    wait_for("target-armed");
    assert_eq!(
        capture.on_hid(pull_left, home_at, Some(number), held_at),
        NativeAction::Drag(number)
    );
    assert_eq!(
        capture.on_hid(left_up, home_at, Some(number), held_at + 230),
        NativeAction::Deliver
    );
    wait_for("ended");
    command(Command::TargetEnded {
        id: identity.clone(),
        generation: 2,
        native_ended_uptime_ms: 1000.0003,
    });
    assert_eq!(
        wait_for("target-ended-verified")["physicalUpUptimeMs"],
        1000.00023
    );
    command(Command::Finish {
        id: identity,
        generation: 2,
    });
    assert!(!capture.on_input(click[0], home_at));
    assert!(!capture.on_input(click[1], home_at));

    capture.stop();
    source_thread.join().unwrap();
    assert_eq!(host_clipboard.read().as_deref(), Some("Windows 回到 Mac"));
    let target_result = target_thread.join().unwrap();
    assert!(
        target_result.is_ok() || target_result.unwrap_err().kind() == io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn paired_file_transfer_streams_and_rejects_corrupt_batches() {
    use std::fs;
    use std::io::Cursor;

    use edgebridge_core::file_transfer;
    use edgebridge_core::manifest::{Entry, Kind};
    use sha2::{Digest, Sha256};

    let reference = vec![0xda; 140_000];
    let manifest = [
        Entry {
            name: "测试 ZIP".into(),
            kind: Kind::Directory,
        },
        Entry {
            name: "测试 ZIP/探测.zip".into(),
            kind: Kind::File {
                size: reference.len() as u64,
                sha256: format!("{:x}", Sha256::digest(&reference)),
            },
        },
    ];
    for corrupted in [false, true] {
        let host = identity();
        let target = identity();
        let target_pin = target.certificate.clone();
        let host_pin = host.certificate.clone();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let expected_bytes = reference.clone();
        let join = thread::spawn(move || {
            let incoming = listener.accept().unwrap().0;
            let link = paired::accept(incoming, target, host_pin).unwrap();
            let inbox = tempfile::tempdir().unwrap();
            let received = file_transfer::receive(link, inbox.path(), 200_000);
            if corrupted {
                assert!(received.is_err());
            } else {
                let verified = received.unwrap();
                assert_eq!(verified.paths().len(), 1);
                assert_eq!(
                    fs::read(verified.paths()[0].join("探测.zip")).unwrap(),
                    expected_bytes
                );
                verified.close().unwrap();
            }
            assert_eq!(fs::read_dir(inbox).unwrap().count(), 0);
        });

        let socket = TcpStream::connect(address).unwrap();
        let link = paired::connect(
            socket,
            host,
            target_pin,
            ServerName::try_from("localhost").unwrap(),
        )
        .unwrap();
        let mut source = reference.clone();
        if corrupted {
            source[131_072] ^= 0x01;
        }
        let sent = file_transfer::send(link, &manifest, 200_000, |index| {
            assert_eq!(index, 1);
            Ok(Cursor::new(&source))
        });
        assert_eq!(sent.is_err(), corrupted);
        join.join().unwrap();
    }
}
