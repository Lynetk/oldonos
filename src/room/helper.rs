//! The helper: a stopped speaker the receiver joins for a few seconds, until it leads its own group. Rooms that start at
//! the same time share one; the last of them gives it back. If all others play, one of our own playing speakers helps.
use std::net::Ipv4Addr;
use std::sync::Arc;

use crate::room::context::Context;
use crate::speakers::registry::{Found, Loan};
use crate::speakers::snapshot::helper_in_use;
use crate::speakers::soap::Result;

pub struct Helper {
    uuid: String,
    pub ip: Ipv4Addr,
    pub name: String,
    /// None: it plays for another room and goes on with it
    loan: Option<Arc<Loan>>,
}

impl Helper {
    /// `own`: no other room may share it.
    pub fn borrow(ctx: &Context, found: Found, own: bool) -> Result<Self> {
        let uuid = match &found {
            Found::Free(reservation) => reservation.uuid.clone(),
            Found::Lent(loan) => loan.reservation.uuid.clone(),
            Found::Playing(uuid) => uuid.clone(),
        };
        let helper = |ip, loan| Helper { name: ctx.directory.name(&uuid), uuid: uuid.clone(), ip, loan };
        let unknown = "address of the helper unknown";
        Ok(match found {
            Found::Lent(loan) => helper(loan.ip, Some(loan)),
            Found::Playing(_) => helper(ctx.directory.ip(&uuid).ok_or(unknown)?, None),
            Found::Free(reservation) => {
                let ip = ctx.directory.ip(&uuid).ok_or(unknown)?;
                let before = ctx.snapshots.take(&*ctx.speakers, &uuid, ip)?;
                let loan = Loan { reservation, ip, before };
                helper(ip, Some(if own { Arc::new(loan) } else { ctx.registry.lend(loan) }))
            }
        })
    }

    pub fn uuid(&self) -> &str {
        &self.uuid
    }

    pub fn plays(&self) -> bool {
        self.loan.is_none()
    }

    /// The promotion takes the receiver out of the helper's group; see to it if it did not. Others may still be in it.
    pub fn separate(&self, ctx: &Context, slug: &str, receiver: &str, meanwhile: impl FnMut()) {
        let (ip, uuid) = (self.ip, self.uuid());
        let gone = || ctx.speakers.group_state(ip, uuid).is_ok_and(|group| !group.members.iter().any(|m| m == receiver));
        if ctx.wait_until(gone, meanwhile) {
            return;
        }
        log!("[{slug}] helper not separated -> RemoveMember");
        if let Err(e) = ctx.speakers.remove_member(ip, receiver) {
            log!("[{slug}]   RemoveMember: {e}");
        }
    }

    /// The last room gives it back as it was.
    pub fn release(self, ctx: &Context, slug: &str) {
        let last = self.loan.and_then(|loan| ctx.registry.give_back(loan));
        let Some(Loan { ip, before, reservation }) = last else { return };
        let (speakers, uuid) = (&*ctx.speakers, &reservation.uuid);
        if !helper_in_use(speakers, ip, &before) {
            return ctx.snapshots.restore(speakers, slug, uuid, ip, &before);
        }
        log!("[{slug}] helper {ip} is in use now -> leaving its playback alone");
        match speakers.set_mute(ip, before.mute) { // we had muted it
            Ok(()) => ctx.snapshots.forget(uuid),
            Err(e) => log!("[{slug}] helper unmute: {e}"),
        }
    }
}
