// SPDX-License-Identifier: MIT

use std::collections::VecDeque;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::input::{Button, Edge, Input, Key, Screen};

pub const SOURCE_RELEASE_MARKER: u32 = 0x4542_4745;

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
enum Phase {
    Prepared,
    Ready(u64),
    Committing,
    Switching { lease: Option<u64> },
    Entered,
    Finishing,
}

#[derive(Debug)]
struct Handoff {
    id: String,
    generation: u32,
    deadline: u64,
    phase: Phase,
}

#[derive(Clone, Copy, Debug)]
struct Press {
    generation: u32,
    when: u64,
    dragged: bool,
    logical_release: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    pub(crate) generation: u32,
    pub(crate) position: u16,
}

/// Compatible with the existing local gesture coordinator for Mac -> Windows.
/// Only the desktop input backend provides physical observations.
pub struct Route {
    source: String,
    target: String,
    edge: Edge,
    screen: Screen,
    helper: Option<u32>,
    last_heartbeat: Option<u64>,
    primary: bool,
    next_generation: u32,
    press: Option<Press>,
    cursor: (i32, i32),
    outward: u64,
    candidate: Option<(u32, u64)>,
    retired: u32,
    handoff: Option<Handoff>,
    seq: u64,
    events: VecDeque<Value>,
}

impl Route {
    pub fn new(source: String, target: String, edge: Edge, screen: Screen) -> Self {
        Self {
            source,
            target,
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
            seq: 0,
            events: VecDeque::new(),
        }
    }

    pub fn observe(&mut self, input: Input, cursor: (i32, i32), primary: bool, now: u64) -> bool {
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
                        when: now,
                        dragged: false,
                        logical_release: false,
                    });
                }
            }
            Input::Move { dx, dy } if primary && (dx != 0 || dy != 0) => {
                if let Some(press) = self.press.as_mut() {
                    press.dragged = true;
                    if self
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
            } => {
                if let Some(press) = self.press.take() {
                    if self.phase() == Some(Phase::Entered) {
                        self.phase_with_deadline(Phase::Finishing, now, 3_000);
                        self.session_event("ended", Some("released"));
                    } else if !matches!(self.phase(), Some(Phase::Finishing) | None) {
                        self.cancel("released-before-entry");
                    }
                    return press.logical_release;
                }
            }
            Input::Key {
                key: Key(41),
                down: true,
            } => self.cancel("escape"),
            _ => {}
        }
        false
    }

    /// Consume the unique permission for the helper's local logical button-up.
    /// The physical button remains pressed until a separate HID event arrives.
    pub fn allow_source_release(
        &mut self,
        generation: u32,
        source_pid: u32,
        x: i32,
        now: u64,
    ) -> bool {
        let Some(handoff) = &self.handoff else {
            return false;
        };
        if handoff.phase != Phase::Committing
            || handoff.generation != generation
            || now > handoff.deadline
            || !self.heartbeat_alive(now)
            || !self.primary
            || self.helper != Some(source_pid)
            || self.edge_distance(x) > 2
        {
            return false;
        }
        let Some(press) = self.press.as_mut() else {
            return false;
        };
        if press.generation != generation || press.logical_release {
            return false;
        }
        press.logical_release = true;
        true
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
            Command::Status => {
                self.emit(json!({
                    "event": "status", "onPrimary": self.primary, "held": self.press.is_some(),
                    "generation": self.next_generation, "screen": if self.primary { &self.source } else { &self.target }
                }));
            }
            Command::Prepare {
                id,
                source,
                target,
                edge,
                observed_generation,
                observed_uptime_ms,
            } => {
                let valid_press = self.press.is_some_and(|press| {
                    press.generation == observed_generation
                        && press.generation > self.retired
                        && press.dragged
                        && !press.logical_release
                        && observed_uptime_ms >= press.when as f64
                        && observed_uptime_ms <= now.saturating_add(2) as f64
                        && now as f64 - observed_uptime_ms <= 2_000.0
                });
                if !valid_press
                    || !self.primary
                    || !self.heartbeat_alive(now)
                    || self.helper.is_none()
                    || self.handoff.is_some()
                    || !uuid(&id)
                    || self.candidate.map(|(generation, _)| generation) != Some(observed_generation)
                    || source != self.source
                    || target != self.target
                    || edge != self.edge_name()
                    || self.edge_distance(self.cursor.0) > 128
                {
                    self.emit(json!({"event": "rejected", "id": id, "reason": "source-or-generation-unavailable"}));
                } else {
                    self.retired = observed_generation;
                    self.handoff = Some(Handoff {
                        id,
                        generation: observed_generation,
                        deadline: now + 5_000,
                        phase: Phase::Prepared,
                    });
                    self.session_event("prepared", None);
                }
            }
            Command::Ready { id, generation }
                if self.matches(&id, generation) && self.phase() == Some(Phase::Prepared) =>
            {
                self.phase_with_deadline(Phase::Ready(self.outward), now, 30_000);
                self.session_event("ready", None);
            }
            Command::SourceAccepted { id, generation }
                if self.matches(&id, generation) && self.phase() == Some(Phase::Committing) =>
            {
                if self
                    .press
                    .is_some_and(|press| press.logical_release && press.generation == generation)
                    && self.primary
                    && self.edge_distance(self.cursor.0) <= 2
                    && self.heartbeat_alive(now)
                {
                    self.phase_with_deadline(Phase::Switching { lease: None }, now, 2_000);
                    return Some(Switch {
                        generation,
                        position: self.screen.position(self.cursor.1),
                    });
                }
                self.cancel("source-release-unverified");
            }
            Command::Cancel { id, generation }
                if self.handoff.as_ref().is_some_and(|handoff| {
                    handoff.id == id
                        && generation.is_none_or(|generation| generation == handoff.generation)
                }) && self.phase() != Some(Phase::Finishing) =>
            {
                self.cancel("coordinator-cancelled");
            }
            Command::Finish { id, generation }
                if self.matches(&id, generation) && self.phase() == Some(Phase::Finishing) =>
            {
                self.session_event("finished", None);
                self.handoff = None;
            }
            _ => {}
        }
        None
    }

    pub fn switching(&mut self, generation: u32, lease: Option<u64>) -> bool {
        if let Some(handoff) = &mut self.handoff
            && handoff.generation == generation
            && handoff.phase == (Phase::Switching { lease: None })
        {
            if lease.is_some() {
                handoff.phase = Phase::Switching { lease };
                return true;
            } else {
                self.cancel("input-switch-unavailable");
            }
        }
        false
    }

    pub fn waiting_for(&self, lease: u64, now: u64) -> bool {
        self.handoff.as_ref().is_some_and(|handoff| {
            handoff.phase == (Phase::Switching { lease: Some(lease) }) && now < handoff.deadline
        }) && self.primary
            && self.edge_distance(self.cursor.0) <= 2
            && self.heartbeat_alive(now)
            && self.press.is_some_and(|press| press.logical_release)
    }

    pub fn input_returned(&mut self) {
        self.primary = true;
    }

    pub fn input_activated(&mut self, lease: u64, now: u64) {
        if self.phase() != Some(Phase::Switching { lease: Some(lease) }) {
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
        if matches!(
            self.phase(),
            Some(Phase::Prepared | Phase::Ready(_) | Phase::Committing)
        ) && (!self.primary || self.edge_distance(self.cursor.0) > 128)
        {
            self.cancel("source-left");
        }
        if self.phase() == Some(Phase::Committing) && self.edge_distance(self.cursor.0) > 2 {
            self.cancel("edge-left");
        }
        if matches!(self.phase(), Some(Phase::Ready(baseline)) if self.outward > baseline)
            && self.edge_distance(self.cursor.0) <= 2
        {
            self.phase_with_deadline(Phase::Committing, now, 2_000);
            self.session_event("commit", None);
        }

        let candidate = self.press.filter(|press| {
            press.dragged
                && self.primary
                && self.helper.is_some()
                && self.heartbeat_alive(now)
                && self.edge_distance(self.cursor.0) <= 128
                && match self.phase() {
                    Some(
                        Phase::Prepared
                        | Phase::Ready(_)
                        | Phase::Committing
                        | Phase::Switching { .. },
                    ) => true,
                    None => press.generation > self.retired,
                    _ => false,
                }
        });
        if let Some((generation, _)) = self.candidate
            && candidate.is_none_or(|press| press.generation != generation)
        {
            self.candidate = None;
            self.candidate_event("candidate-ended", generation, now);
        }
        if let Some(press) = candidate
            && self.candidate.is_none_or(|(_, next)| now >= next)
        {
            self.candidate = Some((press.generation, now.saturating_add(100)));
            self.candidate_event("candidate", press.generation, now);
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

    fn edge_distance(&self, x: i32) -> u32 {
        let edge = self.screen.entry(self.edge, 0).0;
        x.abs_diff(edge)
    }

    fn edge_name(&self) -> &'static str {
        match self.edge {
            Edge::Left => "left",
            Edge::Right => "right",
        }
    }

    fn phase(&self) -> Option<Phase> {
        self.handoff.as_ref().map(|handoff| handoff.phase)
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
        if let Some(handoff) = self.handoff.as_mut() {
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
    }

    fn emit(&mut self, mut value: Value) {
        self.seq += 1;
        value["seq"] = self.seq.into();
        self.events.push_back(value);
    }

    fn candidate_event(&mut self, event: &'static str, generation: u32, now: u64) {
        self.emit(json!({
            "event": event, "generation": generation, "held": self.press.is_some(), "leaseMs": 300,
            "source": &self.source, "target": &self.target, "edge": self.edge_name(), "observedUptimeMs": now
        }));
    }

    fn session_event(&mut self, event: &'static str, reason: Option<&'static str>) {
        if let Some(handoff) = &self.handoff {
            self.emit(json!({"event": event, "id": &handoff.id, "generation": handoff.generation, "reason": reason}));
        }
    }
}

fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && id != "00000000-0000-0000-0000-000000000000"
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
    const OUT: Input = Input::Move { dx: 3, dy: 0 };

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
}
