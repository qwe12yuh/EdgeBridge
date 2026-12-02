// SPDX-License-Identifier: MIT

#[cfg(any(target_os = "macos", windows))]
fn main() -> std::io::Result<()> {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::path::PathBuf;

    #[cfg(target_os = "macos")]
    use edgebridge_core::desktop::macos::app::run;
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
    #[cfg(target_os = "macos")]
    let drag = if args.len() == 9 && args[5] == "--drag-route" && !probe {
        let path = PathBuf::from(&args[6]);
        let source = args[7].to_str().filter(|name| !name.is_empty());
        let target = args[8].to_str().filter(|name| !name.is_empty());
        match (source, target) {
            (Some(source), Some(target)) if source != target => {
                let drag = (path, source.to_owned(), target.to_owned());
                args.truncate(5);
                Some(drag)
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "drag route requires two distinct screen names",
                ));
            }
        }
    } else {
        None
    };
    if args.len() != 5 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: edgebridge-input [--probe] PORT left|right|auto LOCAL_CERT LOCAL_KEY PEER_CERT [--drag-route SOCKET MAC WIN]",
        ));
    }
    let port = args[0]
        .to_str()
        .and_then(|arg| arg.parse::<u16>().ok())
        .filter(|port| *port >= 1024)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid local port"))?;
    let edge = match args[1].to_str() {
        Some("left") => Some(Edge::Left),
        Some("right") => Some(Edge::Right),
        Some("auto") if cfg!(windows) => None,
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
    #[cfg(target_os = "macos")]
    let edge = edge.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Mac must specify left or right",
        )
    })?;
    run(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        edge,
        identity,
        expected,
        probe,
        #[cfg(target_os = "macos")]
        drag,
    )
}

#[cfg(windows)]
fn run(
    address: std::net::SocketAddrV4,
    edge: Option<edgebridge_core::input::Edge>,
    identity: edgebridge_core::paired::Identity,
    expected: rustls::pki_types::CertificateDer<'static>,
    probe: bool,
) -> std::io::Result<()> {
    use std::io;
    use std::net::TcpListener;

    use edgebridge_core::clipboard;
    use edgebridge_core::desktop::windows::{self, Desktop};
    use edgebridge_core::{paired, relay};

    let listener = TcpListener::bind(address)?;
    if probe {
        use edgebridge_core::wire::Frame;
        let (socket, _) = listener.accept()?;
        let mut peer = paired::accept(socket, identity, expected)?;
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
    for socket in listener.incoming() {
        let peer = paired::accept(
            socket?,
            edgebridge_core::paired::Identity {
                certificate: identity.certificate.clone(),
                private_key: identity.private_key.clone_key(),
            },
            expected.clone(),
        );
        if let Err(error) =
            peer.and_then(|peer| relay::target(peer, &mut Desktop, screen, edge, &mut clipboard))
        {
            eprintln!("Input session ended: {error}");
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "input capture pilot requires macOS and Windows",
    ))
}
