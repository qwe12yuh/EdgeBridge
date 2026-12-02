// SPDX-License-Identifier: MIT

use std::io::{self, Read, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver as Commands, RecvTimeoutError, SyncSender};
use std::time::Duration;

use crate::clipboard::{self, Clipboard};
use crate::input::{Edge, Input, LocalAction, Receiver, Router, Screen};
use crate::paired::Paired;
use crate::wire::{Frame, VERSION};

/// The producer is called from the input hook. The consumer alone performs
/// socket I/O, keeping the hook independent of peer and network latency.
pub struct Capture {
    router: Mutex<Router>,
    commands: SyncSender<Frame>,
    stopped: AtomicBool,
}

impl Capture {
    pub fn new(screen: Screen, edge: Edge) -> (Self, Commands<Frame>) {
        let (commands, receiver) = mpsc::sync_channel(128);
        let router = Mutex::new(Router::new(screen, edge));
        (
            Self {
                router,
                commands,
                stopped: AtomicBool::new(false),
            },
            receiver,
        )
    }

    /// Returns true when the event should be suppressed on the host.
    pub fn on_input(&self, input: Input, point: (i32, i32)) -> bool {
        let Ok(mut router) = self.router.lock() else {
            return false;
        };
        let action = router.capture(input, point);
        if self.stopped.load(Ordering::Acquire) {
            router.disconnect();
            return matches!(action, LocalAction::Suppress | LocalAction::Forward { .. });
        }
        let frame = match action {
            LocalAction::Deliver => return false,
            LocalAction::Suppress => return true,
            LocalAction::Offer { lease, position } => Frame::Offer { lease, position },
            LocalAction::Forward { lease, input } => Frame::Input { lease, input },
        };
        if self.commands.try_send(frame).is_err() {
            self.stopped.store(true, Ordering::Release);
            router.disconnect();
        }
        matches!(action, LocalAction::Forward { .. })
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        if let Ok(mut router) = self.router.lock() {
            router.disconnect();
        }
    }
}

pub fn host<S: Read + Write>(
    mut peer: Paired<S>,
    capture: &Capture,
    commands: Commands<Frame>,
    screen: Screen,
    edge: Edge,
    place: impl Fn(i32, i32) -> io::Result<()>,
    clipboard: &mut impl Clipboard,
) -> io::Result<()> {
    let result = host_inner(&mut peer, capture, commands, screen, edge, place, clipboard);
    capture.stop();
    result
}

fn host_inner<S: Read + Write>(
    peer: &mut Paired<S>,
    capture: &Capture,
    commands: Commands<Frame>,
    screen: Screen,
    edge: Edge,
    place: impl Fn(i32, i32) -> io::Result<()>,
    clipboard: &mut impl Clipboard,
) -> io::Result<()> {
    expect(
        peer,
        Frame::Hello { version: VERSION },
        Frame::Hello { version: VERSION },
    )?;
    let mut heartbeat = 0;
    while !capture.stopped.load(Ordering::Acquire) {
        match commands.recv_timeout(Duration::from_millis(500)) {
            Ok(Frame::Offer { lease, position }) => {
                expect(
                    peer,
                    Frame::Offer { lease, position },
                    Frame::Accepted { lease },
                )?;
                let accepted = capture.router.lock().map_err(poisoned)?.acknowledge(lease);
                let next = if accepted {
                    Frame::Activated {
                        lease,
                        clipboard: clipboard::bounded(clipboard),
                    }
                } else {
                    Frame::Cancel { lease }
                };
                expect(peer, next, Frame::Applied { lease })?;
            }
            Ok(frame @ Frame::Input { lease, .. }) => {
                if !capture.router.lock().map_err(poisoned)?.is_remote(lease) {
                    expect(peer, Frame::Cancel { lease }, Frame::Applied { lease })?;
                    continue;
                }
                peer.send(&frame)?;
                match peer.receive()? {
                    Some(Frame::Applied { lease: active }) if lease == active => {}
                    Some(Frame::Return {
                        lease: active,
                        position,
                        clipboard: update,
                    }) if active == lease => {
                        let returned = capture
                            .router
                            .lock()
                            .map_err(poisoned)?
                            .return_to_host(lease);
                        let answer = if returned {
                            let (x, y) = screen.inside(edge, position);
                            place(x, y)?;
                            if let Some(text) = update {
                                clipboard.write(text);
                            }
                            Frame::Returned { lease }
                        } else {
                            Frame::Applied { lease }
                        };
                        peer.send(&answer)?;
                    }
                    _ => return Err(bad_reply()),
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                heartbeat += 1;
                expect(
                    peer,
                    Frame::Ping {
                        sequence: heartbeat,
                    },
                    Frame::Pong {
                        sequence: heartbeat,
                    },
                )?;
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(_) => return Err(bad_reply()),
        }
    }
    Ok(())
}

/// Uses primary-screen coordinates. The platform adapter owns any DPI conversion.
pub trait Destination {
    fn cursor(&mut self) -> io::Result<(i32, i32)>;
    fn place(&mut self, x: i32, y: i32) -> io::Result<()>;
    fn apply(&mut self, input: Input) -> io::Result<()>;
}

pub fn target<S: Read + Write>(
    mut peer: Paired<S>,
    desktop: &mut impl Destination,
    screen: Screen,
    edge: Edge,
    clipboard: &mut impl Clipboard,
) -> io::Result<()> {
    let mut receiver = Receiver::default();
    let result = receive_input(&mut peer, desktop, screen, edge, &mut receiver, clipboard);
    let mut release_error = None;
    for release in receiver.disconnect() {
        if let Err(error) = desktop.apply(release) {
            release_error = Some(error);
        }
    }
    result.and(release_error.map_or(Ok(()), Err))
}

fn receive_input<S: Read + Write>(
    peer: &mut Paired<S>,
    desktop: &mut impl Destination,
    screen: Screen,
    edge: Edge,
    receiver: &mut Receiver,
    clipboard: &mut impl Clipboard,
) -> io::Result<()> {
    if peer.receive()? != Some(Frame::Hello { version: VERSION }) {
        return Err(bad_reply());
    }
    peer.send(&Frame::Hello { version: VERSION })?;
    let mut activated = false;
    let mut initial_text = None;
    while let Some(frame) = peer.receive()? {
        match frame {
            Frame::Ping { sequence } => peer.send(&Frame::Pong { sequence })?,
            Frame::Offer { lease, position } if receiver.enter(lease) => {
                peer.send(&Frame::Accepted { lease })?;
                match peer.receive()? {
                    Some(Frame::Activated {
                        lease: active,
                        clipboard: text,
                    }) if active == lease => {
                        let (x, y) = screen.inside(edge, position);
                        if let Some(text) = text {
                            clipboard.write(text);
                        }
                        initial_text = clipboard::bounded(clipboard);
                        desktop.place(x, y)?;
                        activated = true;
                    }
                    Some(Frame::Cancel { lease: active }) if active == lease => {
                        release(desktop, receiver, lease)?;
                    }
                    _ => return Err(bad_reply()),
                }
                peer.send(&Frame::Applied { lease })?;
            }
            Frame::Cancel { lease } => {
                if receiver.has_lease(lease) {
                    release(desktop, receiver, lease)?;
                    activated = false;
                }
                peer.send(&Frame::Applied { lease })?;
            }
            Frame::Input { lease, input } if activated && receiver.has_lease(lease) => {
                let should_return = if let Input::Move { dx, .. } = input
                    && receiver.is_idle(lease)
                {
                    let (x, y) = desktop.cursor()?;
                    screen.crossing(edge, x, y, dx)
                } else {
                    None
                };
                if let Some(position) = should_return {
                    let update = clipboard::bounded(clipboard)
                        .filter(|text| Some(text) != initial_text.as_ref());
                    peer.send(&Frame::Return {
                        lease,
                        position,
                        clipboard: update,
                    })?;
                    match peer.receive()? {
                        Some(Frame::Returned { lease: active }) if active == lease => {
                            release(desktop, receiver, lease)?;
                            activated = false;
                        }
                        Some(Frame::Applied { lease: active }) if active == lease => {}
                        _ => return Err(bad_reply()),
                    }
                } else {
                    desktop.apply(input)?;
                    receiver.apply(lease, input);
                    peer.send(&Frame::Applied { lease })?;
                }
            }
            _ => return Err(bad_reply()),
        }
    }
    Ok(())
}

fn release(desktop: &mut impl Destination, receiver: &mut Receiver, lease: u64) -> io::Result<()> {
    let mut result = Ok(());
    for input in receiver.leave(lease).ok_or_else(bad_reply)? {
        if let Err(error) = desktop.apply(input) {
            result = Err(error);
        }
    }
    result
}

fn expect<S: Read + Write>(peer: &mut Paired<S>, frame: Frame, reply: Frame) -> io::Result<()> {
    peer.send(&frame)?;
    if peer.receive()? != Some(reply) {
        return Err(bad_reply());
    }
    Ok(())
}

fn bad_reply() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unexpected input relay message")
}

fn poisoned<T>(_: std::sync::PoisonError<T>) -> io::Error {
    io::Error::other("capture state unavailable")
}
