//! Things that the user pulls from one window to another with the mouse.
//!
//! The program that has them starts this while a button is held in its window. From then on, no
//! program gets anything from the mouse. Only the one below the pointer hears what there is, and
//! says whether it wants that. It can read the things while they are above it, or after they were
//! let go there, but not when they only have passed by.

use std::sync::{Mutex, PoisonError};

use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource, WEnum,
    backend::ClientId,
    protocol::{
        wl_data_device::WlDataDevice,
        wl_data_device_manager::DndAction,
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::WlDataSource,
        wl_surface::WlSurface,
    },
};

use crate::{
    clipboard::Contents,
    desktop::Desktop,
    input::{CTRL, SHIFT, Target},
    surfaces::Key,
};

/// Sources and offers say since this version what is done with the things.
const WITH_ACTIONS: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// The things are above the program.
    Above,
    /// They are its own now, but it may still have to read them.
    Dropped,
    Over,
}

/// Belongs to what one program hears about the things.
pub struct Offered {
    source: WlDataSource,
    step: Mutex<Step>,
}

impl Offered {
    fn step(&self) -> Step {
        *self.step.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns what it was before.
    fn set_step(&self, step: Step) -> Step {
        let mut place = self.step.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::replace(&mut place, step)
    }
}

/// The program below the pointer.
struct Above {
    surface: Key,
    device: WlDataDevice,
    offer: WlDataOffer,
    is_wanted: bool,
    /// All that it can do with the things, and what it would like best.
    wishes: (DndAction, DndAction),
    action: DndAction,
}

pub struct Pulled {
    source: WlDataSource,
    above: Option<Above>,
}

impl Pulled {
    /// Whether something happens when the user lets go here.
    pub fn is_wanted(&self) -> bool {
        let needs_action = self.source.version() >= WITH_ACTIONS;
        self.above.as_ref().is_some_and(|above| {
            let has_action = !needs_action || !above.action.is_empty();
            above.is_wanted && has_action && self.source.is_alive()
        })
    }
}

/// What both programs can do. The user decides with a key, and then the one that gets the things.
fn choose(from: DndAction, (to, best): (DndAction, DndAction), held: u32) -> DndAction {
    let both = from & to;
    let by_key = match held & (CTRL | SHIFT) {
        CTRL => DndAction::Copy,
        SHIFT => DndAction::Move,
        _ => DndAction::empty(),
    };
    let mut choices = [by_key, best, DndAction::Copy, DndAction::Move].into_iter();
    let choice = choices.find(|it| !it.is_empty() && both.contains(*it));
    choice.unwrap_or(DndAction::empty())
}

impl Desktop {
    /// A program can only start this where the user holds a button.
    pub fn start_pull(&mut self, device: &WlDataDevice, source: WlDataSource, from: &WlSurface) {
        let is_held = self.pointer.is_held_in(|key| {
            let surface = self.surfaces.get(&key);
            surface.is_some_and(|it| it.resource.id().same_client_as(&from.id()))
        });
        let is_own = device.id().same_client_as(&from.id());
        if self.is_locked || !is_held || !is_own || self.clipboard.has(&source) {
            source.cancelled();
            return;
        }
        self.close_popups(None);
        self.pointer.pulled = Some(Pulled {
            source,
            above: None,
        });
        self.focus_pointer(None);
        self.pull_on(0);
    }

    /// The pointer has moved, or something else is below it.
    pub fn pull_on(&mut self, time: u32) {
        let Some(is_alive) = self.pointer.pulled.as_ref().map(|it| it.source.is_alive()) else {
            return;
        };
        if !is_alive {
            self.cancel_pull();
            return;
        }
        self.wants_frame = true;
        let below = match self.target_at(self.pointer.place()) {
            Target::Surface(key, origin) => Some((key, origin)),
            _ => None,
        };
        let above = self
            .pointer
            .pulled
            .as_ref()
            .and_then(|it| it.above.as_ref());
        if above.map(|above| above.surface) == below.map(|(key, _)| key) {
            if let Some((above, (_, origin))) = above.zip(below) {
                let (x, y) = self.pointer.within(origin);
                above.device.motion(time, x, y);
            }
            return;
        }
        self.leave_pulled();
        let next = below.and_then(|(key, origin)| {
            let place = self.pointer.within(origin);
            self.offer_pulled(key, place)
        });
        if let Some(pulled) = &mut self.pointer.pulled {
            pulled.above = next;
        }
    }

    /// Tells the program of a surface what is above it.
    fn offer_pulled(&mut self, key: Key, (x, y): (f64, f64)) -> Option<Above> {
        let serial = self.new_serial();
        let source = self.pointer.pulled.as_ref()?.source.clone();
        let surface = self.surfaces.get(&key)?.resource.clone();
        let device = self.clipboard.device_of(&surface)?;
        let offered = Offered {
            source: source.clone(),
            step: Mutex::new(Step::Above),
        };
        let offer = device
            .client()?
            .create_resource::<WlDataOffer, Offered, Self>(&self.display, device.version(), offered)
            .ok()?;
        device.data_offer(&offer);
        let contents = source.data::<Contents>()?;
        contents
            .kinds()
            .into_iter()
            .for_each(|kind| offer.offer(kind));
        let copy = DndAction::Copy;
        if offer.version() >= WITH_ACTIONS {
            offer.source_actions(contents.actions(&source));
        }
        device.enter(serial, &surface, x, y, Some(&offer));
        // Old programs do not say what they do with it.
        let has_wishes = offer.version() >= WITH_ACTIONS;
        let wishes = if has_wishes { DndAction::empty() } else { copy };
        let mut above = Above {
            surface: key,
            device,
            offer,
            is_wanted: false,
            wishes: (wishes, wishes),
            action: DndAction::empty(),
        };
        above.action = choose(contents.actions(&source), above.wishes, 0);
        Some(above)
    }

    fn leave_pulled(&mut self) {
        let pulled = self.pointer.pulled.as_mut();
        let Some(above) = pulled.and_then(|pulled| pulled.above.take()) else {
            return;
        };
        if let Some(offered) = above.offer.data::<Offered>() {
            offered.set_step(Step::Over);
        }
        above.device.leave();
    }

    /// The user or a program has another wish.
    pub fn choose_action(&mut self) {
        let held = self.keyboard.pressed();
        let Some(pulled) = &mut self.pointer.pulled else {
            return;
        };
        let source = &pulled.source;
        let (Some(above), Some(contents)) = (&mut pulled.above, source.data::<Contents>()) else {
            return;
        };
        let action = choose(contents.actions(source), above.wishes, held);
        if action != above.action {
            above.action = action;
            if above.offer.version() >= WITH_ACTIONS {
                above.offer.action(action);
            }
            if source.version() >= WITH_ACTIONS {
                source.action(action);
            }
        }
        self.wants_frame = true;
    }

    /// The button is let go.
    pub fn drop_pulled(&mut self) {
        let is_wanted = self.pointer.pulled.as_ref().is_some_and(Pulled::is_wanted);
        if !is_wanted {
            self.cancel_pull();
            return;
        }
        let Some(pulled) = self.pointer.pulled.take() else {
            return;
        };
        if let Some(above) = pulled.above {
            if let Some(offered) = above.offer.data::<Offered>() {
                offered.set_step(Step::Dropped);
            }
            above.device.drop();
            if pulled.source.version() >= WITH_ACTIONS {
                pulled.source.dnd_drop_performed();
            }
        }
        self.wants_frame = true;
    }

    /// Nobody gets the things. Returns whether there were some.
    pub fn cancel_pull(&mut self) -> bool {
        self.leave_pulled();
        let Some(pulled) = self.pointer.pulled.take() else {
            return false;
        };
        pulled.source.cancelled();
        self.wants_frame = true;
        true
    }

    fn above(&mut self, offer: &WlDataOffer) -> Option<&mut Above> {
        let above = self.pointer.pulled.as_mut()?.above.as_mut()?;
        (above.offer == *offer).then_some(above)
    }
}

impl Dispatch<WlDataOffer, Offered> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        offer: &WlDataOffer,
        request: wl_data_offer::Request,
        offered: &Offered,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        let source = &offered.source;
        match request {
            wl_data_offer::Request::Accept { mime_type, .. } => {
                if let Some(above) = desktop.above(offer) {
                    above.is_wanted = mime_type.is_some();
                    source.target(mime_type);
                    desktop.wants_frame = true;
                }
            }
            wl_data_offer::Request::SetActions {
                dnd_actions: WEnum::Value(all),
                preferred_action: WEnum::Value(best),
            } => {
                if let Some(above) = desktop.above(offer) {
                    above.wishes = (all, best);
                    desktop.choose_action();
                }
            }
            wl_data_offer::Request::Receive { mime_type, fd } if offered.step() != Step::Over => {
                source.send(mime_type, std::os::fd::AsFd::as_fd(&fd));
            }
            wl_data_offer::Request::Finish => {
                let was_dropped = offered.set_step(Step::Over) == Step::Dropped;
                if was_dropped && source.version() >= WITH_ACTIONS {
                    source.dnd_finished();
                }
            }
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, offer: &WlDataOffer, offered: &Offered) {
        let was_dropped = offered.set_step(Step::Over) == Step::Dropped;
        if was_dropped && offered.source.version() >= WITH_ACTIONS {
            // An old program has no other way to say that it has everything.
            match offer.version() >= WITH_ACTIONS {
                true => offered.source.cancelled(),
                false => offered.source.dnd_finished(),
            }
        }
        if let Some(above) = desktop.above(offer) {
            above.is_wanted = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_decide_what_happens_if_both_can_do_it() {
        let (copy, move_) = (DndAction::Copy, DndAction::Move);
        let (both, none) = (copy | move_, DndAction::empty());
        assert_eq!(choose(both, (both, move_), 0), move_);
        assert_eq!(choose(both, (both, move_), CTRL), copy);
        assert_eq!(choose(both, (both, copy), SHIFT), move_);
        assert_eq!(choose(copy, (both, move_), SHIFT), copy);
        assert_eq!(choose(copy, (move_, move_), 0), none);
        assert_eq!(choose(both, (none, none), CTRL), none);
    }
}
