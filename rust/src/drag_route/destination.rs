// SPDX-License-Identifier: MIT

pub(super) const START_MARKER: u32 = 0x4542_4453;
pub(super) const CLEANUP_MARKER: u32 = 0x4542_4455;

#[derive(Clone, Copy)]
struct Permit {
    generation: u32,
    nonce: u64,
    pid: u32,
    window: u32,
    number: i32,
    expires: u64,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Issued,
    Admitted,
    Verified,
    Armed,
}

#[derive(Clone, Copy)]
struct PendingUp {
    generation: u32,
    pid: u32,
    window: u32,
    delivered: bool,
}

#[derive(Default)]
pub(super) struct Destination {
    permit: Option<Permit>,
    pending_up: Option<PendingUp>,
    cleanup: Option<(PendingUp, u64)>,
}

impl Destination {
    pub(super) fn issue(
        &mut self,
        generation: u32,
        pid: u32,
        window: u32,
        number: i32,
        now: u64,
    ) -> Option<(u64, u64)> {
        if self.permit.is_some() || self.pending_up.is_some() {
            return None;
        }
        let mut random = [0; 4];
        getrandom::fill(&mut random).ok()?;
        let nonce = (u64::from(START_MARKER) << 32) | u64::from(u32::from_ne_bytes(random));
        let expires = now.saturating_add(300);
        self.permit = Some(Permit {
            generation,
            nonce,
            pid,
            window,
            number,
            expires,
            phase: Phase::Issued,
        });
        Some((nonce, expires))
    }

    pub(super) fn admit(
        &mut self,
        nonce: u64,
        source_pid: u32,
        number: i32,
        held: Option<u32>,
        now: u64,
    ) -> Option<bool> {
        let permit = self
            .permit
            .as_mut()
            .filter(|permit| permit.nonce == nonce && permit.phase == Phase::Issued)?;
        if held != Some(permit.generation)
            || source_pid != permit.pid
            || number != permit.number
            || now > permit.expires
        {
            self.permit = None;
            return Some(false);
        }
        permit.phase = Phase::Admitted;
        self.pending_up = Some(PendingUp {
            generation: permit.generation,
            pid: permit.pid,
            window: permit.window,
            delivered: false,
        });
        Some(true)
    }

    pub(super) fn annotate(
        &mut self,
        nonce: u64,
        source_pid: u32,
        target_pid: u32,
        window: u32,
        held: Option<u32>,
        now: u64,
    ) -> Option<bool> {
        let permit = self
            .permit
            .as_mut()
            .filter(|permit| permit.nonce == nonce && permit.phase == Phase::Admitted)?;
        if held != Some(permit.generation)
            || source_pid != permit.pid
            || target_pid != permit.pid
            || window != permit.window
            || now > permit.expires
        {
            self.permit = None;
            return Some(false);
        }
        permit.phase = Phase::Verified;
        if let Some(up) = &mut self.pending_up {
            up.delivered = true;
        }
        Some(true)
    }

    pub(super) fn arm(&mut self, generation: u32) -> bool {
        let Some(permit) = self
            .permit
            .as_mut()
            .filter(|permit| permit.generation == generation && permit.phase == Phase::Verified)
        else {
            return false;
        };
        permit.phase = Phase::Armed;
        true
    }

    pub(super) fn verified(&self, generation: u32) -> bool {
        self.permit.is_some_and(|permit| {
            permit.generation == generation
                && matches!(permit.phase, Phase::Verified | Phase::Armed)
        })
    }

    pub(super) fn armed(&self, generation: u32) -> bool {
        self.permit
            .is_some_and(|permit| permit.generation == generation && permit.phase == Phase::Armed)
    }

    pub(super) fn revoke(&mut self) {
        self.permit = None;
    }

    pub(super) fn physical_up(&mut self, generation: u32, deliver_as_drop: bool, now: u64) -> bool {
        let Some(up) = self
            .pending_up
            .take()
            .filter(|up| up.generation == generation)
        else {
            return false;
        };
        if deliver_as_drop {
            return false;
        }
        self.cleanup = Some((up, now.saturating_add(300)));
        true
    }

    pub(super) fn check_cleanup(
        &mut self,
        generation: u32,
        pid: u32,
        window: u32,
        now: u64,
    ) -> bool {
        if self
            .cleanup
            .is_none_or(|(up, _)| up.generation != generation)
        {
            return false;
        }
        self.cleanup.take().is_some_and(|(up, until)| {
            up.delivered && pid == up.pid && window == up.window && now <= until
        })
    }
}
