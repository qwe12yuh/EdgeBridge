// SPDX-License-Identifier: MIT

use std::fs::{self, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::drag_route::{Command, Route};
use crate::relay::Capture;

const MAX_COMMAND: usize = 16 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

pub struct Socket {
    listener: UnixListener,
    path: PathBuf,
    identity: (u64, u64),
}

impl Socket {
    pub fn bind(path: PathBuf) -> io::Result<Self> {
        let parent = path
            .parent()
            .filter(|parent| parent.is_absolute())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "use an absolute drag socket path",
                )
            })?;
        let metadata = fs::symlink_metadata(parent)?;
        // An owner-only directory restricts all control connections to this user.
        if !metadata.is_dir()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != unsafe { libc::geteuid() }
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "drag socket needs a private directory owned by this user",
            ));
        }
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        let socket = Self {
            listener,
            path,
            identity: (metadata.dev(), metadata.ino()),
        };
        fs::set_permissions(&socket.path, Permissions::from_mode(0o600))?;
        socket.listener.set_nonblocking(true)?;
        Ok(socket)
    }

    pub fn serve(
        self,
        capture: &Capture,
        route: &Arc<Mutex<Route>>,
        clock: fn() -> u64,
    ) -> io::Result<()> {
        while !capture.is_stopped() {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    let result = serve_client(stream, capture, route, clock);
                    route.lock().map_err(state_error)?.disconnect();
                    if let Err(error) = result {
                        eprintln!("Drag coordinator disconnected: {error}");
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(POLL_INTERVAL)
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        if same_socket(&self.path, self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn same_socket(path: &Path, identity: (u64, u64)) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == identity)
}

fn serve_client(
    mut stream: UnixStream,
    capture: &Capture,
    route: &Arc<Mutex<Route>>,
    clock: fn() -> u64,
) -> io::Result<()> {
    stream.set_read_timeout(Some(POLL_INTERVAL))?;
    stream.set_write_timeout(Some(Duration::from_millis(200)))?;
    let mut input = Vec::with_capacity(1024);
    let mut buffer = [0; 1024];

    while !capture.is_stopped() {
        match stream.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => {
                for &byte in &buffer[..read] {
                    if byte == b'\n' {
                        let command: Command =
                            serde_json::from_slice(&input).map_err(io::Error::other)?;
                        input.clear();
                        let request = route.lock().map_err(state_error)?.command(command, clock());
                        if let Some(request) = request {
                            capture.switch_file_drag(request);
                        }
                    } else {
                        if input.len() == MAX_COMMAND {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "drag command exceeds frame limit",
                            ));
                        }
                        input.push(byte);
                    }
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return Err(error),
        }
        let events: Vec<_> = {
            let mut route = route.lock().map_err(state_error)?;
            route.tick(clock());
            route.drain().collect()
        };
        for mut event in events {
            if event["event"] == "status" {
                event["inputConnected"] = capture.is_connected().into();
                event["clipboardConnected"] = capture.clipboard_connected().into();
                event["inputIdle"] = capture.idle_on_primary().into();
                event["inputPid"] = std::process::id().into();
            }
            serde_json::to_writer(&mut stream, &event).map_err(io::Error::other)?;
            stream.write_all(b"\n")?;
        }
    }
    Ok(())
}

fn state_error<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("drag state unavailable")
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};

    use super::*;
    use crate::input::{Button, Edge, Input, Screen};

    #[test]
    fn only_private_socket_directories_are_accepted() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o755)).unwrap();
        let endpoint = root.path().join("route.sock");
        assert_eq!(
            Socket::bind(endpoint.clone()).err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let first = Socket::bind(endpoint.clone()).unwrap();
        assert!(Socket::bind(endpoint.clone()).is_err());
        assert!(endpoint.exists());
        drop(first);
        assert!(!endpoint.exists());
    }

    #[test]
    fn coordinator_can_register_and_prepare_through_its_existing_json_lines_protocol() {
        let root = tempfile::tempdir().unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let endpoint = root.path().join("route.sock");
        let socket = Socket::bind(endpoint.clone()).unwrap();
        let screen = Screen::new(1920, 1080).unwrap();
        let (capture, _) = Capture::new(screen, Edge::Right);
        let route = Arc::new(Mutex::new(Route::new(
            "Mac".into(),
            "Win".into(),
            Edge::Right,
            screen,
        )));
        let capture = Arc::new(capture.attach_drag(Arc::clone(&route), || 1000));
        let worker = {
            let capture = Arc::clone(&capture);
            std::thread::spawn(move || socket.serve(&capture, &route, || 1000))
        };
        let stream = UnixStream::connect(endpoint).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let read = |reader: &mut BufReader<&UnixStream>| -> serde_json::Value {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str(&line).unwrap()
        };
        (&stream).write_all(b"{\"command\":\"source-helper\",\"pid\":52}\n{\"command\":\"heartbeat\"}\n{\"command\":\"status\"}\n").unwrap();
        assert_eq!(read(&mut reader)["event"], "status");
        capture.on_input(
            Input::Button {
                button: Button::Left,
                down: true,
            },
            (1910, 540),
        );
        capture.on_input(Input::Move { dx: 15, dy: 0 }, (1919, 540));
        let candidate = read(&mut reader);
        assert_eq!(candidate["event"], "candidate");
        assert_eq!(candidate["source"], "Mac");
        assert_eq!(candidate["target"], "Win");
        (&stream).write_all(b"{\"command\":\"prepare\",\"id\":\"c5e925e5-1bcd-4ff1-82aa-7c56c6a5d1c1\",\"source\":\"Mac\",").unwrap();
        (&stream).write_all(b"\"target\":\"Win\",\"edge\":\"right\",\"observedGeneration\":1,\"observedUptimeMs\":1000}\n").unwrap();
        assert_eq!(read(&mut reader)["event"], "prepared");
        capture.stop();
        worker.join().unwrap().unwrap();
    }
}
