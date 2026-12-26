//! The windows of all programs, for a panel. The desktop only tells programs that it has started.

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, event_created_child, protocol::wl_seat::WlSeat,
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{
        self as handle, State as Kind, ZwlrForeignToplevelHandleV1 as Handle,
    },
    zwlr_foreign_toplevel_manager_v1::{self as manager, ZwlrForeignToplevelManagerV1 as Manager},
};

use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1::{self as group, ExtWorkspaceGroupHandleV1 as Group},
    ext_workspace_handle_v1::{self as space, ExtWorkspaceHandleV1 as Space},
    ext_workspace_manager_v1::{self as spaces, ExtWorkspaceManagerV1 as Spaces},
};

use crate::{Event, State};

#[derive(Clone, Debug, PartialEq)]
pub struct Workspace {
    handle: Space,
    pub name: String,
    pub is_active: bool,
}

impl Workspace {
    pub(crate) fn show(&self, state: &State) {
        self.handle.activate();
        if let Some(manager) = &state.workspace_manager {
            manager.commit();
        }
    }
}

/// A window, maybe of another program.
#[derive(Clone, Debug, PartialEq)]
pub struct Other {
    handle: Handle,
    pub title: String,
    /// The name of the program.
    pub name: String,
    pub is_active: bool,
    pub is_minimized: bool,
    pub is_maximized: bool,
    /// The desktop has said everything about it.
    is_known: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Activate,
    Minimize,
    Maximize,
    Restore,
    Close,
}

impl Other {
    /// Stays the same as long as the window is there.
    pub fn number(&self) -> u32 {
        self.handle.id().protocol_id()
    }

    pub(crate) fn act(&self, action: Action, seat: &WlSeat) {
        match action {
            Action::Activate => self.handle.activate(seat),
            Action::Minimize => self.handle.set_minimized(),
            Action::Maximize => self.handle.set_maximized(),
            Action::Restore => self.handle.unset_maximized(),
            Action::Close => self.handle.close(),
        }
    }
}

impl State {
    pub(crate) fn known_others(&self) -> impl Iterator<Item = &Other> {
        self.others.iter().filter(|other| other.is_known)
    }
}

impl Dispatch<Manager, ()> for State {
    fn event(
        state: &mut Self,
        _: &Manager,
        event: manager::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let manager::Event::Toplevel { toplevel } = event {
            state.others.push(Other {
                handle: toplevel,
                title: String::new(),
                name: String::new(),
                is_active: false,
                is_minimized: false,
                is_maximized: false,
                is_known: false,
            });
        }
    }

    event_created_child!(State, Manager, [
        manager::EVT_TOPLEVEL_OPCODE => (Handle, ()),
    ]);
}

impl Dispatch<Handle, ()> for State {
    fn event(
        state: &mut Self,
        handle: &Handle,
        event: handle::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(number) = state.others.iter().position(|it| it.handle == *handle) else {
            return;
        };
        let other = &mut state.others[number];
        match event {
            handle::Event::Title { title } => other.title = title,
            handle::Event::AppId { app_id } => other.name = app_id,
            handle::Event::State { state } => {
                let has = |wanted: Kind| {
                    let states = &mut state.as_chunks::<4>().0.iter();
                    states.any(|it| u32::from_ne_bytes(*it) == wanted as u32)
                };
                other.is_active = has(Kind::Activated);
                other.is_minimized = has(Kind::Minimized);
                other.is_maximized = has(Kind::Maximized);
            }
            handle::Event::Done => {
                other.is_known = true;
                state.events.push_back(Event::Others);
            }
            handle::Event::Closed => {
                handle.destroy();
                state.others.remove(number);
                state.events.push_back(Event::Others);
            }
            _ => {}
        }
    }
}

impl Dispatch<Spaces, ()> for State {
    fn event(
        state: &mut Self,
        manager: &Spaces,
        event: spaces::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            spaces::Event::Workspace { workspace } => {
                state.workspace_manager = Some(manager.clone());
                state.workspaces.push(Workspace {
                    handle: workspace,
                    name: String::new(),
                    is_active: false,
                });
            }
            spaces::Event::Done => state.events.push_back(Event::Others),
            _ => {}
        }
    }

    event_created_child!(State, Spaces, [
        spaces::EVT_WORKSPACE_GROUP_OPCODE => (Group, ()),
        spaces::EVT_WORKSPACE_OPCODE => (Space, ()),
    ]);
}

impl Dispatch<Group, ()> for State {
    fn event(
        _: &mut Self,
        _: &Group,
        _: group::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<Space, ()> for State {
    fn event(
        state: &mut Self,
        handle: &Space,
        event: space::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(at) = state.workspaces.iter().position(|it| it.handle == *handle) else {
            return;
        };
        match event {
            space::Event::Name { name } => state.workspaces[at].name = name,
            space::Event::State { state: now } => {
                let is_active = now
                    .into_result()
                    .is_ok_and(|now| now.contains(space::State::Active));
                state.workspaces[at].is_active = is_active;
            }
            space::Event::Removed => {
                handle.destroy();
                state.workspaces.remove(at);
            }
            _ => {}
        }
    }
}
