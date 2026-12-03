// SPDX-License-Identifier: MIT

pub fn run(
    address: std::net::SocketAddrV4,
    edge: crate::input::Edge,
    identity: crate::paired::Identity,
    expected: rustls::pki_types::CertificateDer<'static>,
    probe: bool,
    drag: Option<(std::path::PathBuf, String, String)>,
) -> std::io::Result<()> {
    use std::io;
    use std::net::TcpStream;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use crate::clipboard;
    use crate::desktop::macos::{self, Captured};
    use crate::drag_route::{DESTINATION_START_MARKER, NativeAction, Route, SOURCE_RELEASE_MARKER};
    use crate::drag_socket::Socket;
    use crate::input::{Button, Input};
    use crate::{paired, relay};
    use core_foundation::runloop::CFRunLoop;
    use rustls::pki_types::ServerName;

    let socket = TcpStream::connect_timeout(&address.into(), Duration::from_secs(3))?;
    let mut peer = paired::connect(
        socket,
        identity,
        expected,
        ServerName::try_from("localhost").unwrap(),
    )?;
    if probe {
        use crate::wire::Frame;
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
    let mut route = None;
    let mut socket = None;
    let capture = if let Some((path, source, target)) = drag {
        socket = Some(Socket::bind(path)?);
        let state = Arc::new(Mutex::new(Route::new(source, target, edge, screen)));
        route = Some(Arc::clone(&state));
        capture.attach_drag(state, macos::uptime_ms)
    } else {
        capture
    };
    let capture = Arc::new(capture);
    let drag_worker = socket.zip(route.clone()).map(|(socket, state)| {
        let capture = Arc::clone(&capture);
        thread::spawn(move || socket.serve(&capture, &state, macos::uptime_ms))
    });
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

    let decide = |check: &dyn Fn(&mut Route) -> bool| {
        if route
            .as_ref()
            .is_some_and(|route| route.lock().is_ok_and(|mut state| check(&mut state)))
        {
            NativeAction::Deliver
        } else {
            NativeAction::Suppress
        }
    };
    let tap = macos::run_capture(route.is_some(), |sample| match sample {
        Captured::Input {
            event:
                Input::Button {
                    button: Button::Left,
                    down: false,
                },
            x,
            source_pid,
            tag,
            ..
        } if tag as u32 == SOURCE_RELEASE_MARKER => decide(&|state| {
            state.allow_source_release((tag >> 32) as u32, source_pid, x, macos::uptime_ms())
        }),
        Captured::Input {
            event:
                Input::Button {
                    button: Button::Left,
                    down: true,
                },
            source_pid,
            tag,
            number,
            now_ns,
            ..
        } if (tag >> 32) as u32 == DESTINATION_START_MARKER => {
            decide(&|state| state.admit_destination(tag, source_pid, number, now_ns / 1_000_000))
        }
        Captured::AnnotatedDown {
            tag,
            source,
            target,
            window,
        } => decide(&|state| {
            state.verify_destination(tag, source, target, window, macos::uptime_ms())
        }),
        Captured::AnnotatedBalance {
            generation,
            target,
            window,
        } => decide(&|state| state.verify_balance(generation, target, window, macos::uptime_ms())),
        Captured::DestinationAvailable(available) => {
            if let Some(route) = &route
                && let Ok(mut state) = route.lock()
            {
                state.set_destination_available(available);
            }
            NativeAction::Deliver
        }
        Captured::Input {
            event,
            x,
            y,
            source_pid,
            number,
            now_ns,
            ..
        } if route.is_none() || source_pid == 0 => {
            capture.on_hid(event, (x, y), Some(number), now_ns)
        }
        Captured::Disabled => {
            capture.stop();
            NativeAction::Deliver
        }
        _ => NativeAction::Deliver,
    });
    capture.stop();
    let result = worker
        .join()
        .map_err(|_| io::Error::other("input worker exited"))?;
    let drag_result = if let Some(worker) = drag_worker {
        worker
            .join()
            .map_err(|_| io::Error::other("drag worker exited"))?
    } else {
        Ok(())
    };
    tap.and(result).and(drag_result)
}

#[cfg(feature = "macos-app")]
mod appkit {
    use std::ffi::{CStr, c_char, c_int};
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::path::PathBuf;

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use serde::Deserialize;

    use crate::input::Edge;
    use crate::paired::Identity;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Config {
        port: u16,
        edge: Edge,
        certificate: PathBuf,
        key: PathBuf,
        peer: PathBuf,
        socket: PathBuf,
        mac: String,
        windows: String,
    }

    impl Config {
        fn run(self) -> io::Result<()> {
            if self.port < 1024
                || self.mac.is_empty()
                || self.windows.is_empty()
                || self.mac == self.windows
                || [&self.certificate, &self.key, &self.peer, &self.socket]
                    .iter()
                    .any(|path| !path.is_absolute())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid macOS input configuration",
                ));
            }
            let identity = Identity {
                certificate: CertificateDer::from_pem_file(self.certificate)
                    .map_err(io::Error::other)?,
                private_key: PrivateKeyDer::from_pem_file(self.key).map_err(io::Error::other)?,
            };
            let peer = CertificateDer::from_pem_file(self.peer).map_err(io::Error::other)?;
            super::run(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, self.port),
                self.edge,
                identity,
                peer,
                false,
                Some((self.socket, self.mac, self.windows)),
            )
        }
    }

    /// Runs the input worker until it disconnects. Swift keeps the AppKit
    /// event loop on the main thread of the same signed application.
    ///
    /// # Safety
    /// The caller must supply a valid, non-null NUL-terminated UTF-8 string
    /// that is readable throughout this call.
    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn edgebridge_run_macos_input(config: *const c_char) -> c_int {
        let result = std::panic::catch_unwind(|| -> io::Result<()> {
            if config.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "missing macOS input configuration",
                ));
            }
            let decoded: Config =
                serde_json::from_slice(unsafe { CStr::from_ptr(config) }.to_bytes())
                    .map_err(io::Error::other)?;
            decoded.run()
        });
        match result {
            Ok(Ok(())) => 0,
            Ok(Err(error)) => {
                eprintln!("Input session ended: {error}");
                1
            }
            Err(_) => 2,
        }
    }
}
