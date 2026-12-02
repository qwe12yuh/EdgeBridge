// SPDX-License-Identifier: MIT

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// A physical key uses the USB HID keyboard usage, independent of either OS's key codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Key(pub u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Button {
    Left,
    Middle,
    Right,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Input {
    Move { dx: i32, dy: i32 },
    Scroll { x: i16, y: i16 },
    Key { key: Key, down: bool },
    Button { button: Button, down: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edge {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeReport {
    pub distance: u16,
    pub position: u16,
    pub outward: bool,
}

impl Edge {
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Screen {
    width: u32,
    height: u32,
}

impl Screen {
    pub fn new(width: u32, height: u32) -> Option<Self> {
        if (2..=i32::MAX as u32).contains(&width) && (2..=i32::MAX as u32).contains(&height) {
            Some(Self { width, height })
        } else {
            None
        }
    }

    pub fn entry(self, edge: Edge, position: u16) -> (i32, i32) {
        let x = match edge {
            Edge::Left => 0,
            Edge::Right => self.width as i32 - 1,
        };
        let y = u64::from(position) * u64::from(self.height - 1) / u64::from(u16::MAX);
        (x, y as i32)
    }

    pub(crate) fn inside(self, edge: Edge, position: u16) -> (i32, i32) {
        let (x, y) = self.entry(edge, position);
        let offset = i32::from(self.width > 2);
        match edge {
            Edge::Left => (x + offset, y),
            Edge::Right => (x - offset, y),
        }
    }

    /// Crossing requires outward motion at the boundary, not merely touching it.
    pub fn crossing(self, edge: Edge, x: i32, y: i32, dx: i32) -> Option<u16> {
        let outward = match edge {
            Edge::Left => x <= 0 && dx < 0,
            Edge::Right => x >= self.width as i32 - 1 && dx > 0,
        };
        outward.then(|| self.position(y))
    }

    pub(crate) fn position(self, y: i32) -> u16 {
        let last_y = self.height - 1;
        let y = y.clamp(0, last_y as i32) as u32;
        (u64::from(y) * u64::from(u16::MAX) / u64::from(last_y)) as u16
    }

    pub(crate) fn edge_distance(self, edge: Edge, x: i32) -> u16 {
        u16::try_from(x.abs_diff(self.entry(edge, 0).0)).unwrap_or(u16::MAX)
    }

    pub(crate) fn edge_report(self, edge: Edge, (x, y): (i32, i32), dx: i32) -> EdgeReport {
        EdgeReport {
            distance: self.edge_distance(edge, x),
            position: self.position(y),
            outward: self.crossing(edge, x, y, dx).is_some(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalAction {
    /// Apply to the local desktop without sending to the peer.
    Deliver,
    /// The physical release belongs to input forwarded before a disconnect.
    Suppress,
    /// Suppress locally while the peer is using the input lease.
    Forward { lease: u64, input: Input },
    /// Keep ownership while the native destination has an active file drag.
    FileMove { lease: u64, dx: i32, dy: i32 },
    /// Request a handoff. Keep local ownership until the peer acknowledges it.
    Offer { lease: u64, position: u16 },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Owner {
    #[default]
    Local,
    Offered(u64),
    Remote(u64),
}

/// Source-side state for one connection. Destroy it on reconnect.
#[derive(Debug)]
pub struct Router {
    owner: Owner,
    next_lease: u64,
    peer_edge: Edge,
    screen: Screen,
    held: Held,
    disconnected: Held,
    file_drag: Option<u64>,
    file_return: Option<u64>,
}

impl Router {
    pub fn new(screen: Screen, peer_edge: Edge) -> Self {
        Self {
            owner: Owner::Local,
            next_lease: 1,
            peer_edge,
            screen,
            held: Held::default(),
            disconnected: Held::default(),
            file_drag: None,
            file_return: None,
        }
    }

    pub fn capture(&mut self, input: Input, position: (i32, i32)) -> LocalAction {
        if self.disconnected.contains(input) {
            self.disconnected.update(input);
            return LocalAction::Suppress;
        }
        self.held.update(input);
        if self.file_return.is_some() {
            return LocalAction::Suppress;
        }
        if let Some(lease) = self.file_drag {
            if matches!(
                input,
                Input::Button {
                    button: Button::Left,
                    down: false
                }
            ) {
                self.file_drag = None;
                if self.owner == Owner::Offered(lease) {
                    self.owner = Owner::Local;
                }
                return LocalAction::Suppress;
            }
            if self.owner == Owner::Offered(lease) {
                if !self.held.only_left_button() {
                    self.file_drag = None;
                    self.owner = Owner::Local;
                }
                return LocalAction::Deliver;
            }
            if let Input::Move { dx, dy } = input {
                return LocalAction::FileMove { lease, dx, dy };
            }
        }
        if let Owner::Remote(lease) = self.owner {
            return LocalAction::Forward { lease, input };
        }
        if self.owner == Owner::Local
            && self.held.is_empty()
            && self.disconnected.is_empty()
            && let Input::Move { dx, .. } = input
            && let Some(position) = self
                .screen
                .crossing(self.peer_edge, position.0, position.1, dx)
            && let Some(next) = self.next_lease.checked_add(1)
        {
            let lease = self.next_lease;
            self.next_lease = next;
            self.owner = Owner::Offered(lease);
            return LocalAction::Offer { lease, position };
        }

        // A click or key press before acknowledgement is delivered locally.
        // Invalidate the offer so its release can never be forwarded alone.
        if matches!(self.owner, Owner::Offered(_)) {
            let moved_away = match input {
                Input::Move { dx, .. } => match self.peer_edge {
                    Edge::Left => dx > 0,
                    Edge::Right => dx < 0,
                },
                _ => false,
            };
            if !self.held.is_empty() || moved_away {
                self.owner = Owner::Local;
            }
        }
        LocalAction::Deliver
    }

    pub fn acknowledge(&mut self, lease: u64) -> bool {
        let eligible = if self.file_drag == Some(lease) {
            self.held.only_left_button()
        } else {
            self.held.is_empty()
        };
        if self.owner != Owner::Offered(lease) || !eligible {
            return false;
        }
        self.owner = Owner::Remote(lease);
        true
    }

    pub fn return_to_host(&mut self, lease: u64) -> bool {
        if !self.is_forwarding(lease) || !self.held.is_empty() {
            return false;
        }
        self.owner = Owner::Local;
        true
    }

    pub(crate) fn is_remote(&self, lease: u64) -> bool {
        self.owner == Owner::Remote(lease)
    }

    pub(crate) fn is_forwarding(&self, lease: u64) -> bool {
        self.is_remote(lease) && self.file_return.is_none()
    }

    pub(crate) fn request_file_return(&mut self, lease: u64) -> bool {
        if !self.is_forwarding(lease) || self.file_drag.is_some() || !self.held.only_left_button() {
            return false;
        }
        self.file_return = Some(lease);
        true
    }

    pub(crate) fn confirm_file_return(&mut self, lease: u64) -> bool {
        if self.file_return != Some(lease) || !self.is_remote(lease) {
            return false;
        }
        self.file_return = None;
        self.owner = Owner::Local;
        let left_is_held = self.held.buttons.remove(&Button::Left);
        self.disconnected.buttons.append(&mut self.held.buttons);
        self.disconnected.keys.append(&mut self.held.keys);
        if left_is_held {
            self.held.buttons.insert(Button::Left);
        }
        true
    }

    pub(crate) fn is_primary(&self) -> bool {
        !matches!(self.owner, Owner::Remote(_))
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn idle_on_primary(&self) -> bool {
        self.owner == Owner::Local && self.held.is_empty() && self.disconnected.is_empty()
    }

    pub(crate) fn is_file_offer(&self, lease: u64) -> bool {
        self.file_drag == Some(lease) && self.owner == Owner::Offered(lease)
    }

    pub(crate) fn offer_file_drag(&mut self) -> Option<u64> {
        if self.owner != Owner::Local
            || !self.held.only_left_button()
            || !self.disconnected.is_empty()
        {
            return None;
        }
        let lease = self.next_lease;
        self.next_lease = lease.checked_add(1)?;
        self.owner = Owner::Offered(lease);
        self.file_drag = Some(lease);
        Some(lease)
    }

    /// Restore the local pointer and consume outstanding forwarded physical releases.
    pub fn disconnect(&mut self) {
        let previous = std::mem::take(&mut self.owner);
        self.file_drag = None;
        self.file_return = None;
        if matches!(previous, Owner::Remote(_)) {
            self.disconnected.buttons.append(&mut self.held.buttons);
            self.disconnected.keys.append(&mut self.held.keys);
        }
    }

    pub fn expire_offer(&mut self, lease: u64) {
        if self.owner == Owner::Offered(lease) {
            self.owner = Owner::Local;
            self.file_drag = None;
        }
    }
}

#[derive(Debug, Default)]
struct Held {
    buttons: BTreeSet<Button>,
    keys: BTreeSet<Key>,
}

impl Held {
    fn is_empty(&self) -> bool {
        self.buttons.is_empty() && self.keys.is_empty()
    }

    fn only_left_button(&self) -> bool {
        self.keys.is_empty() && self.buttons.len() == 1 && self.buttons.contains(&Button::Left)
    }

    fn contains(&self, input: Input) -> bool {
        match input {
            Input::Key { key, .. } => self.keys.contains(&key),
            Input::Button { button, .. } => self.buttons.contains(&button),
            _ => false,
        }
    }

    fn update(&mut self, input: Input) {
        match input {
            Input::Key { key, down: true } => {
                self.keys.insert(key);
            }
            Input::Key { key, down: false } => {
                self.keys.remove(&key);
            }
            Input::Button { button, down: true } => {
                self.buttons.insert(button);
            }
            Input::Button {
                button,
                down: false,
            } => {
                self.buttons.remove(&button);
            }
            _ => {}
        }
    }

    fn release_all(&mut self) -> Vec<Input> {
        let buttons = std::mem::take(&mut self.buttons)
            .into_iter()
            .map(|button| Input::Button {
                button,
                down: false,
            });
        let keys = std::mem::take(&mut self.keys)
            .into_iter()
            .map(|key| Input::Key { key, down: false });
        buttons.chain(keys).collect()
    }
}

/// Receiver-side state. The backend applies input only after this lease check.
#[derive(Debug, Default)]
pub struct Receiver {
    lease: Option<u64>,
    last_lease: u64,
    held: Held,
}

impl Receiver {
    pub fn enter(&mut self, lease: u64) -> bool {
        if self.lease.is_some() || lease <= self.last_lease {
            return false;
        }
        self.last_lease = lease;
        self.lease = Some(lease);
        true
    }

    pub fn apply(&mut self, lease: u64, input: Input) -> Option<Input> {
        if self.lease != Some(lease) {
            return None;
        }
        self.held.update(input);
        Some(input)
    }

    pub fn is_idle(&self, lease: u64) -> bool {
        self.lease == Some(lease) && self.held.is_empty()
    }

    pub(crate) fn has_lease(&self, lease: u64) -> bool {
        self.lease == Some(lease)
    }

    pub(crate) fn held_for_drag(&self, lease: u64) -> bool {
        self.has_lease(lease) && self.held.only_left_button()
    }

    pub(crate) fn leave_for_file_drag(&mut self, lease: u64) -> bool {
        if !self.held_for_drag(lease) {
            return false;
        }
        self.lease = None;
        self.held.buttons.remove(&Button::Left);
        true
    }

    pub fn leave(&mut self, lease: u64) -> Option<Vec<Input>> {
        if self.lease != Some(lease) {
            return None;
        }
        self.lease = None;
        Some(self.held.release_all())
    }

    pub fn disconnect(&mut self) -> Vec<Input> {
        self.lease = None;
        self.held.release_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOVE_RIGHT: Input = Input::Move { dx: 1, dy: 0 };
    const PRESS: Input = Input::Button {
        button: Button::Left,
        down: true,
    };
    const RELEASE: Input = Input::Button {
        button: Button::Left,
        down: false,
    };
    const CONTROL: Key = Key(224);

    #[test]
    fn crossing_maps_vertical_position_and_requires_outward_motion() {
        let screen = Screen::new(1920, 1080).unwrap();
        let peer = Screen::new(2560, 1440).unwrap();
        assert_eq!(screen.crossing(Edge::Right, 1919, 400, 0), None);
        assert_eq!(screen.crossing(Edge::Right, 1900, 400, 5), None);
        let position = screen.crossing(Edge::Right, 1919, 540, 2).unwrap();
        let point = peer.entry(Edge::Left, position);
        assert_eq!(point.0, 0);
        assert!((718..=721).contains(&point.1));
        assert_eq!(peer.entry(Edge::Right, u16::MAX), (2559, 1439));
    }

    #[test]
    fn offer_acknowledgement_and_return_preserve_left_and_right_clicks() {
        for edge in [Edge::Left, Edge::Right] {
            let mut router = Router::new(Screen::new(100, 100).unwrap(), edge);
            let mut peer = Receiver::default();
            let (x, dx) = if edge == Edge::Left { (0, -1) } else { (99, 1) };
            let movement = Input::Move { dx, dy: 0 };
            let LocalAction::Offer { lease, .. } = router.capture(movement, (x, 50)) else {
                panic!("outward movement must offer a handoff");
            };
            assert_eq!(router.capture(movement, (x, 50)), LocalAction::Deliver);
            assert!(peer.enter(lease));
            assert!(router.acknowledge(lease));
            for button in [Button::Left, Button::Right] {
                for down in [true, false] {
                    let click = Input::Button { button, down };
                    assert_eq!(
                        router.capture(click, (x, 50)),
                        LocalAction::Forward {
                            lease,
                            input: click
                        }
                    );
                    assert_eq!(peer.apply(lease, click), Some(click));
                    if down {
                        assert!(!peer.is_idle(lease));
                        assert!(!router.return_to_host(lease));
                    }
                }
            }
            assert!(peer.is_idle(lease));
            assert_eq!(peer.leave(lease), Some(Vec::new()));
            assert!(router.return_to_host(lease));
            assert_eq!(router.capture(PRESS, (x, 50)), LocalAction::Deliver);
            assert_eq!(peer.apply(lease, RELEASE), None);
            assert!(!peer.enter(lease));
        }
    }

    #[test]
    fn button_pressed_after_offer_keeps_its_matching_release_local() {
        let mut router = Router::new(Screen::new(100, 100).unwrap(), Edge::Right);
        assert!(matches!(
            router.capture(MOVE_RIGHT, (99, 10)),
            LocalAction::Offer { lease: 1, .. }
        ));
        assert_eq!(router.capture(PRESS, (99, 10)), LocalAction::Deliver);
        assert!(!router.acknowledge(1));
        assert_eq!(router.capture(MOVE_RIGHT, (99, 10)), LocalAction::Deliver);
        assert_eq!(router.capture(RELEASE, (99, 10)), LocalAction::Deliver);
        assert!(matches!(
            router.capture(MOVE_RIGHT, (99, 10)),
            LocalAction::Offer { lease: 2, .. }
        ));
    }

    #[test]
    fn connection_loss_releases_forwarded_keys_and_buttons() {
        let mut router = Router::new(Screen::new(100, 100).unwrap(), Edge::Right);
        let mut peer = Receiver::default();
        router.capture(MOVE_RIGHT, (99, 10));
        assert!(peer.enter(1));
        assert!(router.acknowledge(1));
        let key_down = Input::Key {
            key: CONTROL,
            down: true,
        };
        for input in [PRESS, key_down, key_down] {
            assert_eq!(
                router.capture(input, (99, 10)),
                LocalAction::Forward { lease: 1, input }
            );
            peer.apply(1, input);
        }
        let releases = vec![
            RELEASE,
            Input::Key {
                key: CONTROL,
                down: false,
            },
        ];
        router.disconnect();
        assert_eq!(peer.disconnect(), releases);
        assert!(peer.disconnect().is_empty());
        assert_eq!(peer.apply(1, key_down), None);
        assert_eq!(router.capture(RELEASE, (50, 50)), LocalAction::Suppress);
        assert_eq!(router.capture(PRESS, (50, 50)), LocalAction::Deliver);
    }

    #[test]
    fn retreat_before_acknowledgement_does_not_teleport_the_cursor() {
        let mut router = Router::new(Screen::new(100, 100).unwrap(), Edge::Right);
        assert!(matches!(
            router.capture(MOVE_RIGHT, (99, 10)),
            LocalAction::Offer { lease: 1, .. }
        ));
        assert_eq!(
            router.capture(Input::Move { dx: -1, dy: 0 }, (98, 10)),
            LocalAction::Deliver
        );
        assert!(!router.acknowledge(1));
    }
}
