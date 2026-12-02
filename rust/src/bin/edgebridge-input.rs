// SPDX-License-Identifier: MIT

#[cfg(any(target_os = "macos", windows))]
fn main() -> std::io::Result<()> {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::path::PathBuf;

    use edgebridge_core::input::Edge;
    use edgebridge_core::paired::Identity;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    let mut args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "macos")]
    if args.len() == 1 && (args[0] == "--check-input" || args[0] == "--request-input") {
        let (accessibility, monitoring) =
            edgebridge_core::desktop::macos::input_permissions(args[0] == "--request-input");
        println!("accessibility={accessibility} input-monitoring={monitoring}");
        return Ok(());
    }
    let probe = args.first().is_some_and(|arg| arg == "--probe");
    if probe {
        args.remove(0);
    }
    if args.len() != 5 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: edgebridge-input [--probe] PORT left|right LOCAL_CERT LOCAL_KEY PEER_CERT",
        ));
    }
    let port = args[0]
        .to_str()
        .and_then(|arg| arg.parse::<u16>().ok())
        .filter(|port| *port >= 1024)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid local port"))?;
    let edge = match args[1].to_str() {
        Some("left") => Edge::Left,
        Some("right") => Edge::Right,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected left or right",
            ));
        }
    };
    let identity = Identity {
        certificate: CertificateDer::from_pem_file(PathBuf::from(&args[2]))
            .map_err(io::Error::other)?,
        private_key: PrivateKeyDer::from_pem_file(PathBuf::from(&args[3]))
            .map_err(io::Error::other)?,
    };
    let expected =
        CertificateDer::from_pem_file(PathBuf::from(&args[4])).map_err(io::Error::other)?;
    run(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        edge,
        identity,
        expected,
        probe,
    )
}

#[cfg(target_os = "macos")]
fn run(
    address: std::net::SocketAddrV4,
    edge: edgebridge_core::input::Edge,
    identity: edgebridge_core::paired::Identity,
    expected: rustls::pki_types::CertificateDer<'static>,
    probe: bool,
) -> std::io::Result<()> {
    use std::io;
    use std::net::TcpStream;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use core_foundation::runloop::CFRunLoop;
    use edgebridge_core::clipboard;
    use edgebridge_core::desktop::macos::{self, Captured, Disposition};
    use edgebridge_core::{paired, relay};
    use rustls::pki_types::ServerName;

    let socket = TcpStream::connect_timeout(&address.into(), Duration::from_secs(3))?;
    let mut peer = paired::connect(
        socket,
        identity,
        expected,
        ServerName::try_from("localhost").unwrap(),
    )?;
    if probe {
        use edgebridge_core::wire::Frame;
        peer.send(&Frame::Ping { sequence: 1 })?;
        if peer.receive()? != Some(Frame::Pong { sequence: 1 }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected probe response",
            ));
        }
        println!("Paired Windows endpoint reachable.");
        return Ok(());
    }
    let screen = macos::screen()?;
    let (capture, commands) = relay::Capture::new(screen, edge);
    let capture = Arc::new(capture);
    let worker_capture = Arc::clone(&capture);
    let run_loop = CFRunLoop::get_current();
    let worker = thread::spawn(move || {
        let mut clipboard = clipboard::Native(arboard::Clipboard::new().ok());
        let result = relay::host(
            peer,
            &worker_capture,
            commands,
            screen,
            edge,
            macos::place_cursor,
            &mut clipboard,
        );
        run_loop.stop();
        result
    });

    let tap = macos::run_capture(|sample| match sample {
        Captured::Input { event, x, y } if capture.on_input(event, (x, y)) => Disposition::Suppress,
        Captured::Disabled => {
            capture.stop();
            Disposition::Deliver
        }
        _ => Disposition::Deliver,
    });
    capture.stop();
    let result = worker
        .join()
        .map_err(|_| io::Error::other("input worker exited"))?;
    tap.and(result)
}

#[cfg(windows)]
fn run(
    address: std::net::SocketAddrV4,
    edge: edgebridge_core::input::Edge,
    identity: edgebridge_core::paired::Identity,
    expected: rustls::pki_types::CertificateDer<'static>,
    probe: bool,
) -> std::io::Result<()> {
    use std::io;
    use std::net::TcpListener;

    use edgebridge_core::clipboard;
    use edgebridge_core::desktop::windows::{self, Desktop};
    use edgebridge_core::{paired, relay};

    let (socket, _) = TcpListener::bind(address)?.accept()?;
    let mut peer = paired::accept(socket, identity, expected)?;
    if probe {
        use edgebridge_core::wire::Frame;
        if peer.receive()? != Some(Frame::Ping { sequence: 1 }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected probe message",
            ));
        }
        peer.send(&Frame::Pong { sequence: 1 })?;
        println!("Paired Mac endpoint reachable.");
        return Ok(());
    }
    let screen = windows::screen()?;
    let mut clipboard = clipboard::Native(arboard::Clipboard::new().ok());
    relay::target(peer, &mut Desktop, screen, edge, &mut clipboard)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "input capture pilot requires macOS and Windows",
    ))
}
