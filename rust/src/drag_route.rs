// SPDX-License-Identifier: MIT

mod destination;

use std::collections::VecDeque;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::input::{Button, Edge, EdgeReport, Input, Key, Screen};
use destination::Destination;

pub const SOURCE_RELEASE_MARKER: u32 = 0x4542_4745;
pub const DESTINATION_START_MARKER: u32 = destination::START_MARKER;
pub const DESTINATION_CLEANUP_MARKER: u32 = destination::CLEANUP_MARKER;

const NANOS_PER_MILLI: u64 = 1_000_000;

#[derive(Debug, Deserialize)]
#[serde(
    tag = "command",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum Command {
    Heartbeat,
    Status,
    SourceHelper {
        pid: u32,
    },
    Prepare {
        id: String,
        source: String,
        target: String,
        edge: String,
        observed_generation: u32,
        observed_uptime_ms: f64,
    },
    Ready {
        id: String,
        generation: u32,
    },
    SourceAccepted {
        id: String,
        generation: u32,
        commit_token: Option<String>,
    },
    DestinationStart {
        id: String,
        generation: u32,
        pid: u32,
        window: u32,
        physical_down_event_number: i32,
    },
    TargetStarted {
        id: String,
        generation: u32,
    },
    TargetEnded {
        id: String,
        generation: u32,
        native_ended_uptime_ms: f64,
    },
    Cancel {
        id: String,
        generation: Option<u32>,
    },
    Finish {
        id: String,
        generation: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    ToWindows,
    ToMac,
}

impl Direction {
    fn on_source(self, primary: bool) -> bool {
        primary == (self == Self::ToWindows)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Prepared,
    Ready(u64),
    Committing,
    Switching(Option<u64>),
    Entered,
    Finishing,
}

#[derive(Debug)]
struct Handoff {
    id: String,
    generation: u32,
    direction: Direction,
    deadline: u64,
    phase: Phase,
    commit_token: Option<String>,
    released_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
struct Press {
    generation: u32,
    direction: Direction,
    down_ns: u64,
    event_number: Option<i32>,
    travel: u32,
    logical_release: bool,
    remote_edge: Option<(u64, EdgeReport)>,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    generation: u32,
    direction: Direction,
    refresh_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    pub(crate) generation: u32,
    pub(crate) position: u16,
    pub(crate) direction: Direction,
    pub(crate) source_lease: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeAction {
    Deliver,
    Suppress,
    Hover,
    Drag(i32),
    BalanceRelease(u32),
}

/// The coordinator requests handoffs. HID samples and the authenticated
/// input receiver provide the evidence that allows them to proceed.
pub struct Route {
    mac: String,
    windows: String,
    edge: Edge,
    screen: Screen,
    helper: Option<u32>,
    last_heartbeat: Option<u64>,
    primary: bool,
    next_generation: u32,
    press: Option<Press>,
    cursor: (i32, i32),
    outward: u64,
    candidate: Option<Candidate>,
    retired: u32,
    handoff: Option<Handoff>,
    destination: Destination,
    destination_available: bool,
    seq: u64,
    events: VecDeque<Value>,
}

impl Route {
    pub fn new(mac: String, windows: String, edge: Edge, screen: Screen) -> Self {
        Self {
            mac,
            windows,
            edge,
            screen,
            helper: None,
            last_heartbeat: None,
            primary: true,
            next_generation: 0,
            press: None,
            cursor: (0, 0),
            outward: 0,
            candidate: None,
            retired: 0,
            handoff: None,
            destination: Destination::default(),
            destination_available: false,
            seq: 0,
            events: VecDeque::new(),
        }
    }

    pub fn set_destination_available(&mut self, available: bool) {
        self.destination_available = available;
        if !available && self.direction() == Some(Direction::ToMac) {
            self.cancel("destination-tap-unavailable");
        }
    }

    #[cfg(test)]
    fn observe(&mut self, input: Input, cursor: (i32, i32), primary: bool, now: u64) -> bool {
        self.observe_hid(input, cursor, primary, None, now * NANOS_PER_MILLI)
            == NativeAction::Suppress
    }

    pub fn observe_hid(
        &mut self,
        input: Input,
        cursor: (i32, i32),
        primary: bool,
        number: Option<i32>,
        now_ns: u64,
    ) -> NativeAction {
        self.primary = primary;
        self.cursor = cursor;
        match input {
            Input::Button {
                button: Button::Left,
                down: true,
            } if self.press.is_none() => {
                if let Some(generation) = self.next_generation.checked_add(1) {
                    self.next_generation = generation;
                    self.press = Some(Press {
                        generation,
                        direction: if primary {
                            Direction::ToWindows
                        } else {
                            Direction::ToMac
                        },
                        down_ns: now_ns,
                        event_number: number,
                        travel: 0,
                        logical_release: false,
                        remote_edge: None,
                    });
                }
            }
            Input::Move { dx, dy } => {
                if let Some(press) = &mut self.press {
                    press.travel = press
                        .travel
                        .saturating_add(dx.unsigned_abs())
                        .saturating_add(dy.unsigned_abs());
                    if primary && press.direction == Direction::ToMac {
                        return if self.destination.verified(press.generation)
                            && let Some(number) = press.event_number
                        {
                            NativeAction::Drag(number)
                        } else {
                            NativeAction::Hover
                        };
                    }
                    if primary
                        && self
                            .screen
                            .crossing(self.edge, cursor.0, cursor.1, dx)
                            .is_some()
                    {
                        self.outward = self.outward.saturating_add(1);
                    }
                }
            }
            Input::Button {
                button: Button::Left,
                down: false,
            } => return self.release(number, now_ns),
            Input::Key {
                key: Key(41),
                down: true,
            } => self.cancel("escape"),
            Input::Button { down: true, .. } if self.press.is_some() => {
                self.cancel("additional-button")
            }
            _ => {}
        }
        NativeAction::Deliver
    }

    fn release(&mut self, number: Option<i32>, now_ns: u64) -> NativeAction {
        let Some(press) = self.press.take() else {
            return NativeAction::Deliver;
        };
        let now = now_ns / NANOS_PER_MILLI;
        let returning = press.direction == Direction::ToMac;
        let entered = self.phase() == Some(Phase::Entered);
        let real_appkit_up = returning
            && entered
            && self.primary
            && self.destination.armed(press.generation)
            && press.event_number.is_some()
            && number == press.event_number;
        let needs_balance = self
            .destination
            .physical_up(press.generation, real_appkit_up, now);
        if real_appkit_up || (entered && !returning) {
            if let Some(handoff) = &mut self.handoff {
                handoff.released_ns = Some(now_ns);
            }
            self.phase_with_deadline(Phase::Finishing, now, 3_000);
            self.session_event("ended", Some("released"));
        } else if !matches!(self.phase(), Some(Phase::Finishing) | None) {
            self.cancel(if entered {
                "released-before-target-start"
            } else {
                "released-before-entry"
            });
        }
        if real_appkit_up {
            NativeAction::Deliver
        } else if needs_balance {
            NativeAction::BalanceRelease(press.generation)
        } else if press.logical_release || (returning && self.primary) {
            NativeAction::Suppress
        } else {
            NativeAction::Deliver
        }
    }

    pub(crate) fn remote_generation(&self) -> Option<u32> {
        self.press
            .filter(|press| {
                !self.primary
                    && press.direction == Direction::ToMac
                    && press.event_number.is_some()
                    && self.destination_available
            })
            .map(|press| press.generation)
    }

    pub(crate) fn observe_remote_edge(&mut self, lease: u64, generation: u32, report: EdgeReport) {
        if self.remote_generation() != Some(generation) {
            return;
        }
        if report.outward && report.distance <= 2 {
            self.outward = self.outward.saturating_add(1);
        }
        if let Some(press) = &mut self.press {
            press.remote_edge = Some((lease, report));
        }
    }

    /// Only this synthetic source release is delivered locally. The HID
    /// button remains held for the remainder of the handoff.
    pub fn allow_source_release(
        &mut self,
        generation: u32,
        source_pid: u32,
        x: i32,
        now: u64,
    ) -> bool {
        if !self.handoff.as_ref().is_some_and(|handoff| {
            handoff.direction == Direction::ToWindows
                && handoff.phase == Phase::Committing
                && handoff.generation == generation
                && now <= handoff.deadline
        }) || !self.heartbeat_alive(now)
            || !self.primary
            || self.helper != Some(source_pid)
            || self.screen.edge_distance(self.edge, x) > 2
        {
            return false;
        }
        let Some(press) = self
            .press
            .as_mut()
            .filter(|press| press.generation == generation && !press.logical_release)
        else {
            return false;
        };
        press.logical_release = true;
        true
    }

    pub fn admit_destination(
        &mut self,
        nonce: u64,
        source_pid: u32,
        number: i32,
        now: u64,
    ) -> bool {
        let held = self.held_for_destination(now);
        let result = self.destination.admit(nonce, source_pid, number, held, now);
        if result == Some(false) {
            self.cancel("destination-down-rejected");
        }
        result == Some(true)
    }

    pub fn verify_destination(
        &mut self,
        nonce: u64,
        source: u32,
        target: u32,
        window: u32,
        now: u64,
    ) -> bool {
        let held = self.held_for_destination(now);
        let result = self
            .destination
            .annotate(nonce, source, target, window, held, now);
        if result == Some(false) {
            self.cancel("destination-window-mismatch");
        }
        result == Some(true)
    }

    pub fn verify_balance(&mut self, generation: u32, target: u32, window: u32, now: u64) -> bool {
        self.destination
            .check_cleanup(generation, target, window, now)
    }

    fn held_for_destination(&self, now: u64) -> Option<u32> {
        let handoff = self.handoff.as_ref()?;
        self.press
            .filter(|press| {
                self.destination_available
                    && self.primary
                    && self.heartbeat_alive(now)
                    && handoff.direction == Direction::ToMac
                    && handoff.phase == Phase::Entered
                    && now <= handoff.deadline
                    && press.generation == handoff.generation
            })
            .map(|press| press.generation)
    }

    pub fn command(&mut self, command: Command, now: u64) -> Option<Switch> {
        match command {
            Command::Heartbeat => self.last_heartbeat = Some(now),
            Command::SourceHelper { pid } if pid > 0 => {
                if self.helper.is_some_and(|previous| previous != pid) {
                    self.cancel("source-helper-changed");
                }
                self.helper = Some(pid);
            }
            Command::Status => self.emit(json!({
                "event": "status", "onPrimary": self.primary, "held": self.press.is_some(),
                "generation": self.next_generation, "screen": if self.primary { &self.mac } else { &self.windows },
                "destinationAvailable": self.destination_available, "gestureActive": self.handoff.is_some()
            })),
            Command::Prepare { id, source, target, edge, observed_generation, observed_uptime_ms } => {
                let Some(press) = self.press.filter(|press| {
                    let (src, dst, side) = self.names(press.direction);
                    press.generation == observed_generation && press.generation > self.retired
                        && press.travel >= 6 && !press.logical_release && press.direction.on_source(self.primary)
                        && (press.direction == Direction::ToWindows || self.destination_available)
                        && observed_uptime_ms >= (press.down_ns / NANOS_PER_MILLI) as f64
                        && observed_uptime_ms <= now.saturating_add(2) as f64
                        && now as f64 - observed_uptime_ms <= 2_000.0
                        && self.candidate.is_some_and(|candidate| candidate.generation == press.generation)
                        && source == src && target == dst && edge == side
                        && self.contact(*press).is_some_and(|(_, report)| report.distance <= 128)
                }) else {
                    self.reject(id, "source-or-generation-unavailable");
                    return None;
                };
                if !self.heartbeat_alive(now) || self.helper.is_none() || self.handoff.is_some() || !uuid(&id) {
                    self.reject(id, "source-or-generation-unavailable");
                } else {
                    self.retired = observed_generation;
                    self.handoff = Some(Handoff { id, generation: observed_generation, direction: press.direction,
                        deadline: now + 5_000, phase: Phase::Prepared, commit_token: None, released_ns: None });
                    self.session_event("prepared", None);
                }
            }
            Command::Ready { id, generation } if self.matches(&id, generation) && self.phase() == Some(Phase::Prepared) => {
                self.phase_with_deadline(Phase::Ready(self.outward), now, 30_000);
                self.session_event("ready", None);
            }
            Command::SourceAccepted { id, generation, commit_token }
                if self.matches(&id, generation) && self.phase() == Some(Phase::Committing) =>
            {
                return self.source_accepted(generation, commit_token.as_deref(), now);
            }
            Command::DestinationStart { id, generation, pid, window, physical_down_event_number }
                if self.matches(&id, generation) && self.direction() == Some(Direction::ToMac) =>
            {
                self.start_destination(generation, pid, window, physical_down_event_number, now);
            }
            Command::TargetStarted { id, generation }
                if self.matches(&id, generation) && self.direction() == Some(Direction::ToMac) =>
            {
                if self.held_for_destination(now) == Some(generation) && self.destination.arm(generation) {
                    self.phase_with_deadline(Phase::Entered, now, u64::MAX - now);
                    self.session_event("target-armed", None);
                } else if !self.destination.armed(generation) {
                    self.cancel("destination-down-unverified");
                }
            }
            Command::TargetEnded { id, generation, native_ended_uptime_ms }
                if self.matches(&id, generation) && self.direction() == Some(Direction::ToMac) =>
            {
                self.verify_native_end(native_ended_uptime_ms, now);
            }
            Command::Cancel { id, generation } if self.handoff.as_ref().is_some_and(|handoff| {
                handoff.id == id && generation.is_none_or(|generation| generation == handoff.generation)
                    && handoff.phase != Phase::Finishing
            }) => self.cancel("coordinator-cancelled"),
            Command::Finish { id, generation } if self.matches(&id, generation) && self.phase() == Some(Phase::Finishing) => {
                self.session_event("finished", None);
                self.handoff = None;
                self.destination.revoke();
            }
            _ => {}
        }
        None
    }

    fn source_accepted(
        &mut self,
        generation: u32,
        token: Option<&str>,
        now: u64,
    ) -> Option<Switch> {
        let handoff = self.handoff.as_ref()?;
        let direction = handoff.direction;
        let contact = self
            .press
            .filter(|press| press.generation == generation)
            .and_then(|press| {
                let verified = match direction {
                    Direction::ToWindows => press.logical_release,
                    Direction::ToMac => handoff
                        .commit_token
                        .as_deref()
                        .is_some_and(|expected| token == Some(expected)),
                };
                (verified
                    && direction.on_source(self.primary)
                    && self.heartbeat_alive(now)
                    && now <= handoff.deadline)
                    .then(|| self.contact(press))
                    .flatten()
                    .filter(|(_, report)| report.distance <= 2)
            });
        if let Some((source_lease, report)) = contact {
            self.phase_with_deadline(Phase::Switching(None), now, 2_000);
            Some(Switch {
                generation,
                position: report.position,
                direction,
                source_lease,
            })
        } else {
            self.cancel("source-release-unverified");
            None
        }
    }

    fn start_destination(&mut self, generation: u32, pid: u32, window: u32, number: i32, now: u64) {
        if self.held_for_destination(now) != Some(generation)
            || self.helper != Some(pid)
            || window == 0
            || self.press.and_then(|press| press.event_number) != Some(number)
        {
            self.cancel("destination-start-unavailable");
            return;
        }
        let Some((nonce, expires)) = self.destination.issue(generation, pid, window, number, now)
        else {
            self.cancel("destination-start-unavailable");
            return;
        };
        self.session_event_with(
            "destination-start-permitted",
            json!({
                "pid": pid, "window": window, "physicalDownEventNumber": number,
                "nonce": format!("{nonce:016x}"), "expiresUptimeMs": expires
            }),
        );
    }

    fn verify_native_end(&mut self, native: f64, now: u64) {
        let release = self
            .handoff
            .as_ref()
            .and_then(|handoff| handoff.released_ns)
            .map(millis);
        if self.phase() == Some(Phase::Finishing)
            && let Some(physical) = release
            && native >= physical
            && native <= now.saturating_add(1) as f64
            && now as f64 - physical <= 2_000.0
        {
            self.session_event_with(
                "target-ended-verified",
                json!({
                    "physicalUpUptimeMs": physical, "nativeEndedUptimeMs": native
                }),
            );
        } else {
            self.cancel("native-end-before-verified-release");
        }
    }

    pub fn switching(&mut self, generation: u32, lease: Option<u64>) -> bool {
        if let Some(handoff) = &mut self.handoff
            && handoff.generation == generation
            && handoff.phase == Phase::Switching(None)
        {
            if lease.is_some() {
                handoff.phase = Phase::Switching(lease);
                return true;
            }
            self.cancel("input-switch-unavailable");
        }
        false
    }

    pub(crate) fn can_switch(&self, generation: u32) -> bool {
        self.handoff.as_ref().is_some_and(|handoff| {
            handoff.generation == generation && handoff.phase == Phase::Switching(None)
        })
    }

    pub fn waiting_for(&self, lease: u64, now: u64) -> bool {
        self.handoff.as_ref().is_some_and(|handoff| {
            handoff.direction == Direction::ToWindows
                && handoff.phase == Phase::Switching(Some(lease))
                && now < handoff.deadline
        }) && self.primary
            && self.screen.edge_distance(self.edge, self.cursor.0) <= 2
            && self.heartbeat_alive(now)
            && self.press.is_some_and(|press| press.logical_release)
    }

    pub fn input_returned(&mut self) {
        self.primary = true;
    }

    pub fn input_activated(&mut self, lease: u64, now: u64) {
        if !self.handoff.as_ref().is_some_and(|handoff| {
            handoff.phase == Phase::Switching(Some(lease))
                && handoff.direction == Direction::ToWindows
        }) {
            return;
        }
        if self.press.is_some() && self.heartbeat_alive(now) {
            self.primary = false;
            self.phase_with_deadline(Phase::Entered, now, u64::MAX - now);
            self.session_event("entered", None);
        } else {
            self.cancel("released-before-entry");
        }
    }

    pub(crate) fn file_returned(&mut self, lease: u64, now: u64) {
        self.primary = true;
        if self.direction() != Some(Direction::ToMac)
            || self.phase() != Some(Phase::Switching(Some(lease)))
        {
            return;
        }
        if self.destination_available
            && self.heartbeat_alive(now)
            && let Some(number) = self.press.and_then(|press| press.event_number)
        {
            self.phase_with_deadline(Phase::Entered, now, 2_000);
            self.session_event_with("entered", json!({"physicalDownEventNumber": number}));
        } else {
            self.cancel("released-before-entry");
        }
    }

    pub fn tick(&mut self, now: u64) {
        if self
            .handoff
            .as_ref()
            .is_some_and(|handoff| now >= handoff.deadline)
        {
            self.cancel(if self.phase() == Some(Phase::Finishing) {
                "finish-timeout"
            } else {
                "phase-timeout"
            });
        }
        if self.last_heartbeat.is_some() && !self.heartbeat_alive(now) {
            self.cancel("heartbeat-expired");
        }
        if let Some(press) = self.press
            && matches!(
                self.phase(),
                Some(Phase::Prepared | Phase::Ready(_) | Phase::Committing)
            )
        {
            let distance = self
                .contact(press)
                .map_or(u16::MAX, |(_, report)| report.distance);
            if !press.direction.on_source(self.primary) || distance > 128 {
                self.cancel("source-left");
            } else if self.phase() == Some(Phase::Committing) && distance > 2 {
                self.cancel("edge-left");
            } else if distance <= 2
                && matches!(self.phase(), Some(Phase::Ready(baseline)) if self.outward > baseline)
            {
                self.commit(press.direction, now);
            }
        }
        let available = self.press.filter(|press| {
            press.travel >= 6
                && press.direction.on_source(self.primary)
                && self.helper.is_some()
                && self.heartbeat_alive(now)
                && (press.direction == Direction::ToWindows || self.destination_available)
                && self
                    .contact(*press)
                    .is_some_and(|(_, report)| report.distance <= 128)
                && match self.phase() {
                    Some(
                        Phase::Prepared | Phase::Ready(_) | Phase::Committing | Phase::Switching(_),
                    ) => true,
                    None => press.generation > self.retired,
                    _ => false,
                }
        });
        if let Some(candidate) = self.candidate
            && available.is_none_or(|press| press.generation != candidate.generation)
        {
            self.candidate = None;
            self.candidate_event("candidate-ended", candidate, now);
        }
        if let Some(press) = available
            && self
                .candidate
                .is_none_or(|candidate| now >= candidate.refresh_at)
        {
            let candidate = Candidate {
                generation: press.generation,
                direction: press.direction,
                refresh_at: now.saturating_add(100),
            };
            self.candidate = Some(candidate);
            self.candidate_event("candidate", candidate, now);
        }
    }

    fn commit(&mut self, direction: Direction, now: u64) {
        let token = if direction == Direction::ToMac {
            let mut bytes = [0; 16];
            if getrandom::fill(&mut bytes).is_err() {
                self.cancel("source-token-unavailable");
                return;
            }
            Some(u128::from_ne_bytes(bytes))
        } else {
            None
        };
        let token = token.map(|value| format!("{value:032x}"));
        if let Some(handoff) = &mut self.handoff {
            handoff.commit_token = token.clone();
        }
        self.phase_with_deadline(Phase::Committing, now, 2_000);
        if let Some(token) = token {
            self.session_event_with("commit", json!({"commitToken": token}));
        } else {
            self.session_event("commit", None);
        }
    }

    pub fn drain(&mut self) -> impl Iterator<Item = Value> + '_ {
        self.events.drain(..)
    }

    pub fn disconnect(&mut self) {
        self.cancel("coordinator-disconnected");
        self.helper = None;
        self.last_heartbeat = None;
        self.candidate = None;
        self.events.clear();
    }

    fn contact(&self, press: Press) -> Option<(Option<u64>, EdgeReport)> {
        match press.direction {
            Direction::ToWindows => {
                Some((None, self.screen.edge_report(self.edge, self.cursor, 0)))
            }
            Direction::ToMac => press
                .remote_edge
                .map(|(lease, report)| (Some(lease), report)),
        }
    }

    fn names(&self, direction: Direction) -> (&str, &str, &'static str) {
        let (source, dest, edge) = match direction {
            Direction::ToWindows => (&self.mac, &self.windows, self.edge),
            Direction::ToMac => (&self.windows, &self.mac, self.edge.opposite()),
        };
        (
            source,
            dest,
            if edge == Edge::Left { "left" } else { "right" },
        )
    }

    fn phase(&self) -> Option<Phase> {
        self.handoff.as_ref().map(|handoff| handoff.phase)
    }

    fn direction(&self) -> Option<Direction> {
        self.handoff.as_ref().map(|handoff| handoff.direction)
    }

    fn matches(&self, id: &str, generation: u32) -> bool {
        self.handoff
            .as_ref()
            .is_some_and(|handoff| handoff.id == id && handoff.generation == generation)
    }

    fn heartbeat_alive(&self, now: u64) -> bool {
        self.last_heartbeat
            .is_some_and(|last| now.saturating_sub(last) < 2_000)
    }

    fn phase_with_deadline(&mut self, phase: Phase, now: u64, duration: u64) {
        if let Some(handoff) = &mut self.handoff {
            handoff.phase = phase;
            handoff.deadline = now.saturating_add(duration);
        }
    }

    fn cancel(&mut self, reason: &'static str) {
        if let Some(press) = self.press {
            self.retired = self.retired.max(press.generation);
        }
        self.session_event("cancelled", Some(reason));
        self.handoff = None;
        self.destination.revoke();
    }

    fn reject(&mut self, id: String, reason: &'static str) {
        self.emit(json!({"event": "rejected", "id": id, "reason": reason}));
    }

    fn emit(&mut self, mut value: Value) {
        self.seq += 1;
        value["seq"] = self.seq.into();
        self.events.push_back(value);
    }

    fn candidate_event(&mut self, event: &'static str, candidate: Candidate, now: u64) {
        let (source, target, edge) = self.names(candidate.direction);
        self.emit(json!({
            "event": event, "generation": candidate.generation, "held": self.press.is_some(), "leaseMs": 300,
            "source": source, "target": target, "edge": edge, "observedUptimeMs": now
        }));
    }

    fn session_event(&mut self, event: &'static str, reason: Option<&'static str>) {
        self.session_event_with(event, json!({"reason": reason}));
    }

    fn session_event_with(&mut self, event: &'static str, mut fields: Value) {
        if let Some(handoff) = &self.handoff {
            fields["event"] = event.into();
            fields["id"] = handoff.id.as_str().into();
            fields["generation"] = handoff.generation.into();
            self.emit(fields);
        }
    }
}

fn millis(ns: u64) -> f64 {
    ns as f64 / NANOS_PER_MILLI as f64
}

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id != "00000000-0000-0000-0000-000000000000"
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "c5e925e5-1bcd-4ff1-82aa-7c56c6a5d1c1";
    const PID: u32 = 54;
    const EDGE: (i32, i32) = (1199, 430);
    const DOWN: Input = Input::Button {
        button: Button::Left,
        down: true,
    };
    const UP: Input = Input::Button {
        button: Button::Left,
        down: false,
    };
    const OUT: Input = Input::Move { dx: 6, dy: 0 };

    fn route() -> Route {
        let mut route = Route::new(
            "Mac".into(),
            "Win".into(),
            Edge::Right,
            Screen::new(1200, 800).unwrap(),
        );
        route.command(Command::SourceHelper { pid: PID }, 10);
        route.command(Command::Heartbeat, 10);
        route
    }

    fn events(route: &mut Route) -> Vec<Value> {
        route.drain().collect()
    }

    fn make_candidate(route: &mut Route) {
        route.observe(DOWN, (1140, 430), true, 13);
        route.observe(OUT, EDGE, true, 15);
        route.tick(20);
        let candidate = events(route);
        assert_eq!(candidate[0]["event"], "candidate");
        assert_eq!(candidate[0]["generation"], 1);
        assert_eq!(candidate[0]["leaseMs"], 300);
    }

    fn prepare(generation: u32) -> Command {
        Command::Prepare {
            id: ID.into(),
            source: "Mac".into(),
            target: "Win".into(),
            edge: "right".into(),
            observed_generation: generation,
            observed_uptime_ms: 25.0,
        }
    }

    fn commit(route: &mut Route) {
        make_candidate(route);
        route.command(prepare(1), 30);
        assert_eq!(events(route)[0]["event"], "prepared");
        route.command(
            Command::Ready {
                id: ID.into(),
                generation: 1,
            },
            35,
        );
        route.tick(36);
        assert_eq!(
            events(route)
                .iter()
                .map(|e| e["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["ready"]
        );
        route.observe(OUT, EDGE, true, 40);
        route.tick(41);
        assert_eq!(events(route)[0]["event"], "commit");
    }

    #[test]
    fn source_release_and_physical_release_are_distinct_and_bound_to_the_helper() {
        let mut route = route();
        commit(&mut route);
        assert!(!route.allow_source_release(1, 0, EDGE.0, 43));
        assert!(!route.allow_source_release(2, PID, EDGE.0, 43));
        assert!(!route.allow_source_release(1, PID, EDGE.0 - 3, 43));
        assert!(route.allow_source_release(1, PID, EDGE.0, 43));
        assert!(!route.allow_source_release(1, PID, EDGE.0, 44));
        assert!(events(&mut route).is_empty());
        let request = route
            .command(
                Command::SourceAccepted {
                    id: ID.into(),
                    generation: 1,
                    commit_token: None,
                },
                46,
            )
            .unwrap();
        assert_eq!(request.generation, 1);
        assert!(route.switching(1, Some(17)));
        assert!(route.waiting_for(17, 47));
        route.input_activated(16, 48);
        assert!(events(&mut route).is_empty());
        route.input_activated(17, 49);
        assert_eq!(events(&mut route)[0]["event"], "entered");
        assert!(route.observe(UP, EDGE, false, 51));
        assert_eq!(events(&mut route)[0]["event"], "ended");
        route.command(
            Command::Finish {
                id: ID.into(),
                generation: 1,
            },
            53,
        );
        assert_eq!(events(&mut route)[0]["event"], "finished");
    }

    #[test]
    fn early_release_rejects_a_late_ack_and_ordinary_click_passes_through() {
        let mut route = route();
        commit(&mut route);
        assert!(route.allow_source_release(1, PID, EDGE.0, 43));
        route
            .command(
                Command::SourceAccepted {
                    id: ID.into(),
                    generation: 1,
                    commit_token: None,
                },
                46,
            )
            .unwrap();
        assert!(route.switching(1, Some(17)));
        assert!(route.observe(UP, EDGE, true, 49));
        route.input_activated(17, 50);
        let messages = events(&mut route);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["reason"], "released-before-entry");
        assert!(!route.observe(DOWN, (100, 200), true, 53));
        assert!(!route.observe(UP, (100, 200), true, 54));
        route.tick(55);
        assert!(
            events(&mut route)
                .iter()
                .all(|event| event["event"] != "entered")
        );
    }

    #[test]
    fn stale_request_and_expired_heartbeat_cannot_arm_a_click_catcher() {
        let mut route = route();
        make_candidate(&mut route);
        route.command(prepare(2), 30);
        assert_eq!(events(&mut route)[0]["event"], "rejected");
        route.command(prepare(1), 31);
        assert_eq!(events(&mut route)[0]["event"], "prepared");
        route.tick(2_010);
        let messages = events(&mut route);
        assert_eq!(messages[0]["reason"], "heartbeat-expired");
        assert_eq!(messages[1]["event"], "candidate-ended");
        assert!(!route.allow_source_release(1, PID, EDGE.0, 2_011));
    }

    fn windows_commit(route: &mut Route) -> String {
        route.set_destination_available(true);
        route.observe_hid(DOWN, (1199, 430), false, Some(-73), 15_123_456);
        route.observe_hid(OUT, (1199, 430), false, Some(-73), 17_010_000);
        let contact = EdgeReport {
            distance: 0,
            position: 125,
            outward: true,
        };
        route.observe_remote_edge(3, 17, contact);
        route.tick(19);
        assert!(events(route).is_empty());
        route.observe_remote_edge(3, 1, contact);
        route.tick(20);
        let candidate = &events(route)[0];
        assert_eq!(candidate["source"], "Win");
        assert_eq!(candidate["edge"], "left");
        route.command(
            Command::Prepare {
                id: ID.into(),
                source: "Win".into(),
                target: "Mac".into(),
                edge: "left".into(),
                observed_generation: 1,
                observed_uptime_ms: 20.0,
            },
            23,
        );
        route.command(
            Command::Ready {
                id: ID.into(),
                generation: 1,
            },
            25,
        );
        events(route);
        route.observe_remote_edge(3, 1, contact);
        route.tick(27);
        events(route)[0]["commitToken"].as_str().unwrap().to_owned()
    }

    fn destination_permit(route: &mut Route) -> u64 {
        let token = windows_commit(route);
        let request = route
            .command(
                Command::SourceAccepted {
                    id: ID.into(),
                    generation: 1,
                    commit_token: Some(token),
                },
                28,
            )
            .unwrap();
        assert_eq!(request.direction, Direction::ToMac);
        assert_eq!(request.source_lease, Some(3));
        assert!(route.switching(1, Some(3)));
        route.file_returned(3, 30);
        route.command(
            Command::DestinationStart {
                id: ID.into(),
                generation: 1,
                pid: PID,
                window: 90,
                physical_down_event_number: -73,
            },
            32,
        );
        let permit = events(route)
            .into_iter()
            .find(|event| event["event"] == "destination-start-permitted")
            .unwrap();
        u64::from_str_radix(permit["nonce"].as_str().unwrap(), 16).unwrap()
    }

    #[test]
    fn windows_acceptance_requires_its_commit_token() {
        let mut route = route();
        windows_commit(&mut route);
        assert!(
            route
                .command(
                    Command::SourceAccepted {
                        id: ID.into(),
                        generation: 1,
                        commit_token: Some("stale".into()),
                    },
                    28
                )
                .is_none()
        );
        assert_eq!(events(&mut route)[0]["reason"], "source-release-unverified");
    }

    #[test]
    fn wrong_window_cancels_and_balancing_up_cannot_reach_that_window() {
        let mut route = route();
        let nonce = destination_permit(&mut route);
        assert!(route.admit_destination(nonce, PID, -73, 35));
        assert!(!route.admit_destination(nonce, PID, -73, 35));
        assert!(!route.verify_destination(nonce, PID, 300, 2, 35));
        assert_eq!(
            events(&mut route)[0]["reason"],
            "destination-window-mismatch"
        );
        assert_eq!(
            route.observe_hid(UP, EDGE, true, Some(-73), 36_000_000),
            NativeAction::BalanceRelease(1)
        );
        assert!(!route.verify_balance(1, 300, 2, 36));
        assert!(events(&mut route).is_empty());
    }

    #[test]
    fn early_release_retains_cleanup_after_coordinator_disconnect() {
        let mut route = route();
        let nonce = destination_permit(&mut route);
        assert!(route.admit_destination(nonce, PID, -73, 35));
        assert!(route.verify_destination(nonce, PID, PID, 90, 35));
        route.disconnect();
        assert_eq!(
            route.observe_hid(UP, EDGE, true, Some(-73), 36_100_000),
            NativeAction::BalanceRelease(1)
        );
        assert!(route.verify_balance(1, PID, 90, 36));
        assert!(!route.verify_balance(1, PID, 90, 36));
        assert_eq!(
            route.observe_hid(DOWN, EDGE, true, Some(-72), 37_000_000),
            NativeAction::Deliver
        );
    }

    #[test]
    fn native_end_must_follow_the_verified_physical_release() {
        let mut route = route();
        let nonce = destination_permit(&mut route);
        assert!(route.admit_destination(nonce, PID, -73, 35));
        assert!(route.verify_destination(nonce, PID, PID, 90, 35));
        route.command(
            Command::TargetStarted {
                id: ID.into(),
                generation: 1,
            },
            36,
        );
        assert_eq!(
            route.observe_hid(UP, EDGE, true, Some(-73), 37_300_000),
            NativeAction::Deliver
        );
        route.command(
            Command::TargetEnded {
                id: ID.into(),
                generation: 1,
                native_ended_uptime_ms: 37.2,
            },
            38,
        );
        assert_eq!(
            events(&mut route)[2]["reason"],
            "native-end-before-verified-release"
        );
    }
}
