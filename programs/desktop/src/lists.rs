//! Tells panels which windows there are, and does with them what the user wants there.
//!
//! Only programs that the desktop starts itself hear of this. The titles of windows say much about
//! what somebody does.

use std::collections::HashMap;

use wayland_protocols_wlr::foreign_toplevel::v1::server::{
    zwlr_foreign_toplevel_handle_v1::{self, State, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
};

use crate::{Program, desktop::Desktop, shell::Size, surfaces::Key};

/// What a panel knows about a window.
#[derive(Clone, Debug, Default, PartialEq)]
struct Known {
    title: String,
    app: String,
    states: Vec<u8>,
}

/// One program that shows a list.
struct List {
    manager: ZwlrForeignToplevelManagerV1,
    windows: HashMap<Key, (ZwlrForeignToplevelHandleV1, Known)>,
}

#[derive(Default)]
pub struct Lists(Vec<List>);

impl Desktop {
    fn known(&self, key: Key) -> Option<Known> {
        // The other workspaces have their own.
        let window = self
            .window(key)
            .filter(|it| it.space == self.spaces.current)?;
        let is_active = self.keyboard_window() == Some(key);
        let states = [
            (window.size == Size::Maximized, State::Maximized),
            (window.is_minimized, State::Minimized),
            (is_active, State::Activated),
            (window.size == Size::Fullscreen, State::Fullscreen),
        ];
        let states = states.into_iter().filter(|(is_so, _)| *is_so);
        Some(Known {
            title: window.title.clone(),
            app: window.app.clone(),
            states: states
                .flat_map(|(_, state)| u32::from(state).to_ne_bytes())
                .collect(),
        })
    }

    /// Tells all lists what is new.
    pub fn tell_lists(&mut self) {
        if self.lists.0.is_empty() {
            return;
        }
        // The oldest window comes first, wherever it is on the screen.
        let mut keys = self.stack.clone();
        keys.sort_unstable();
        let now: Vec<(Key, Known)> = keys
            .into_iter()
            .filter_map(|key| Some((key, self.known(key)?)))
            .collect();
        let display = self.display.clone();
        for list in &mut self.lists.0 {
            list.windows.retain(|key, (handle, _)| {
                let is_there = now.iter().any(|(other, _)| other == key);
                if !is_there {
                    handle.closed();
                }
                is_there
            });
            for (key, known) in &now {
                if !list.windows.contains_key(key) {
                    let Some(client) = list.manager.client() else {
                        continue;
                    };
                    let version = list.manager.version();
                    let handle = client.create_resource::<_, _, Self>(&display, version, *key);
                    let Ok(handle) = handle else {
                        continue;
                    };
                    list.manager.toplevel(&handle);
                    // Whatever the window says is new to this one.
                    let nothing = Known {
                        states: vec![0],
                        ..Known::default()
                    };
                    list.windows.insert(*key, (handle, nothing));
                }
                let Some((handle, before)) = list.windows.get_mut(key) else {
                    continue;
                };
                if before == known {
                    continue;
                }
                if before.title != known.title {
                    handle.title(known.title.clone());
                }
                if before.app != known.app {
                    handle.app_id(known.app.clone());
                }
                if before.states != known.states {
                    handle.state(known.states.clone());
                }
                handle.done();
                before.clone_from(known);
            }
        }
    }
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for Desktop {
    fn bind(
        desktop: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        desktop.lists.0.push(List {
            manager: data.init(resource, ()),
            windows: HashMap::new(),
        });
    }

    fn can_view(client: Client, (): &()) -> bool {
        Program::is_trusted(&client)
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request {
            resource.finished();
            desktop.lists.0.retain(|list| list.manager != *resource);
        }
    }

    fn destroyed(
        desktop: &mut Self,
        _: ClientId,
        resource: &ZwlrForeignToplevelManagerV1,
        (): &(),
    ) {
        desktop.lists.0.retain(|list| list.manager != *resource);
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, Key> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        _: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        key: &Key,
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;
        let key = *key;
        if !desktop.stack.contains(&key) {
            return;
        }
        match request {
            Request::Activate { .. } | Request::UnsetMinimized => desktop.activate(key),
            Request::SetMinimized => desktop.minimize(key),
            Request::SetMaximized => desktop.change_size(key, Size::Maximized),
            Request::SetFullscreen { .. } => desktop.change_size(key, Size::Fullscreen),
            Request::UnsetMaximized | Request::UnsetFullscreen => {
                desktop.change_size(key, Size::Normal);
            }
            Request::Close => {
                if let Some(window) = desktop.window(key) {
                    window.close();
                }
            }
            _ => {}
        }
    }
}
