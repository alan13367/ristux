//! Asks programs to say in words what their windows show. See `../../window/describer.xml`.

use std::{collections::HashMap, fs::File, os::unix::fs::FileExt};

use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::ClientId,
};

use crate::{desktop::Desktop, surfaces::Key};

#[allow(
    dead_code,
    non_camel_case_types,
    unused_imports,
    unused_unsafe,
    unused_variables,
    non_upper_case_globals,
    clippy::all
)]
mod generated {
    pub mod server {
        use wayland_server::{self, protocol::*};
        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("../window/describer.xml");
        }
        use self::__interfaces::*;
        wayland_scanner::generate_server_code!("../window/describer.xml");
    }
}

pub use generated::server::ristux_describer_v1::{self, RistuxDescriberV1};

/// The longest answer in bytes.
const LONGEST: u32 = 256 << 10;

#[derive(Default)]
pub struct Describers {
    all: Vec<RistuxDescriberV1>,
    /// What was asked, by its number, and the answer when there is one.
    asked: HashMap<u32, (RistuxDescriberV1, Option<String>)>,
}

impl Desktop {
    /// Asks the program of a window or panel. Returns the number of the question, or nothing if the
    /// program cannot answer.
    pub fn ask_for_words(&mut self, key: Key) -> Option<u32> {
        let surface = self.surfaces.get(&key)?.resource.clone();
        let id = surface.id();
        let mut all = self.describers.all.iter();
        let describer = all.find(|it| it.id().same_client_as(&id))?.clone();
        let number = self.new_serial();
        describer.ask(number, &surface);
        self.describers.asked.insert(number, (describer, None));
        Some(number)
    }

    pub fn has_answer(&self, number: u32) -> bool {
        // Who is gone does not answer any more.
        let asked = self.describers.asked.get(&number);
        asked.is_none_or(|(_, answer)| answer.is_some())
    }

    pub fn take_answer(&mut self, number: u32) -> Option<String> {
        self.describers.asked.remove(&number)?.1
    }
}

impl GlobalDispatch<RistuxDescriberV1, ()> for Desktop {
    fn bind(
        desktop: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<RistuxDescriberV1>,
        (): &(),
        data: &mut DataInit<Self>,
    ) {
        let describer = data.init(resource, ());
        desktop.describers.all.push(describer);
    }
}

impl Dispatch<RistuxDescriberV1, ()> for Desktop {
    fn request(
        desktop: &mut Self,
        _: &Client,
        resource: &RistuxDescriberV1,
        request: ristux_describer_v1::Request,
        (): &(),
        _: &DisplayHandle,
        _: &mut DataInit<Self>,
    ) {
        let ristux_describer_v1::Request::Tell { serial, text, len } = request else {
            return;
        };
        let Some((describer, answer)) = desktop.describers.asked.get_mut(&serial) else {
            return;
        };
        if describer != resource {
            return;
        }
        // Reading at a place never waits: what has none, such as a pipe, gives an error.
        let mut bytes = vec![0; len.min(LONGEST) as usize];
        let mut done = 0;
        let file = File::from(text);
        while let Ok(count @ 1..) = file.read_at(&mut bytes[done..], done as u64) {
            done += count;
        }
        bytes.truncate(done);
        *answer = Some(String::from_utf8_lossy(&bytes).into_owned());
    }

    fn destroyed(desktop: &mut Self, _: ClientId, resource: &RistuxDescriberV1, (): &()) {
        let describers = &mut desktop.describers;
        describers.all.retain(|other| other != resource);
        describers.asked.retain(|_, (other, _)| other != resource);
    }
}
