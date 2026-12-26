//! Tells panels which workspaces there are, and which one is shown: `ext-workspace-v1`.

use wayland_protocols::ext::workspace::v1::server::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1, GroupCapabilities},
    ext_workspace_handle_v1::{
        self, ExtWorkspaceHandleV1, State, WorkspaceCapabilities as Capabilities,
    },
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
};

use crate::{Program, desktop::Desktop};

struct Pager {
    manager: ExtWorkspaceManagerV1,
    group: ExtWorkspaceGroupHandleV1,
    spaces: Vec<ExtWorkspaceHandleV1>,
    /// The one that it knows as the current one.
    current: Option<usize>,
    /// What it wants, until it says that this is all.
    wanted: Option<usize>,
}

#[derive(Default)]
pub struct Pagers(Vec<Pager>);

impl Desktop {
    /// Tells all of them what is new.
    pub fn tell_pagers(&mut self) {
        let (count, current) = (self.settings.workspaces, self.spaces.current);
        let display = self.display.clone();
        for pager in &mut self.pagers.0 {
            if (pager.spaces.len(), pager.current) == (count, Some(current)) {
                continue;
            }
            for space in pager.spaces.drain(count.min(pager.spaces.len())..) {
                pager.group.workspace_leave(&space);
                space.removed();
            }
            let Some(client) = pager.manager.client() else {
                continue;
            };
            while pager.spaces.len() < count {
                let index = pager.spaces.len();
                let version = pager.manager.version();
                let space = client.create_resource::<_, _, Self>(&display, version, index);
                let Ok(space) = space else {
                    return;
                };
                pager.manager.workspace(&space);
                space.name((index + 1).to_string());
                space.capabilities(Capabilities::Activate);
                space.coordinates((index as u32).to_ne_bytes().into());
                space.state(State::empty());
                pager.group.workspace_enter(&space);
                pager.spaces.push(space);
            }
            let last = pager.current.replace(current).filter(|it| *it != current);
            if let Some(last) = last.and_then(|last| pager.spaces.get(last)) {
                last.state(State::empty());
            }
            pager.spaces[current].state(State::Active);
            pager.manager.done();
        }
    }
}

impl GlobalDispatch<ExtWorkspaceManagerV1, ()> for Desktop {
    fn bind(
        desktop: &mut Self,
        display: &DisplayHandle,
        client: &Client,
        resource: New<ExtWorkspaceManagerV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let manager = data.init(resource, ());
        let group = client.create_resource::<_, _, Self>(display, manager.version(), ());
        let Ok(group) = group else {
            return;
        };
        manager.workspace_group(&group);
        group.capabilities(GroupCapabilities::empty());
        desktop.pagers.0.push(Pager {
            manager,
            group,
            spaces: Vec::new(),
            current: None,
            wanted: None,
        });
    }

    fn can_view(client: Client, (): &()) -> bool {
        Program::is_trusted(&client)
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &ExtWorkspaceManagerV1,
        request: ext_workspace_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        match request {
            ext_workspace_manager_v1::Request::Commit => {
                let mut pagers = desktop.pagers.0.iter_mut();
                let pager = pagers.find(|pager| pager.manager == *resource);
                if let Some(space) = pager.and_then(|pager| pager.wanted.take()) {
                    desktop.show_space(space);
                }
            }
            ext_workspace_manager_v1::Request::Stop => {
                resource.finished();
                desktop.pagers.0.retain(|it| it.manager != *resource);
            }
            _ => {}
        }
    }

    fn destroyed(desktop: &mut Self, _: ClientId, resource: &ExtWorkspaceManagerV1, (): &()) {
        desktop.pagers.0.retain(|it| it.manager != *resource);
    }
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for Desktop {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtWorkspaceGroupHandleV1,
        _: ext_workspace_group_handle_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
    }
}

impl Dispatch<ExtWorkspaceHandleV1, usize> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &ExtWorkspaceHandleV1,
        request: ext_workspace_handle_v1::Request,
        index: &usize,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        if let ext_workspace_handle_v1::Request::Activate = request {
            let mut pagers = desktop.pagers.0.iter_mut();
            if let Some(pager) = pagers.find(|pager| pager.spaces.contains(resource)) {
                pager.wanted = Some(*index);
            }
        }
    }
}
