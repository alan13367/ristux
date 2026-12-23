//! Shows or changes the keyboard layout, also for the next start.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

use ristux_userland::{installer_support as inst, sys};

fn main(args: &[&[u8]]) -> i32 {
    match args {
        [] | [_] => {
            let Some(name) = inst::keymap() else {
                inst::eprint(b"loadkeys: this is not the console\n");
                return 1;
            };
            inst::print(&[&name[..], b" (there are: es, es-mac, us)\n"].concat());
            0
        }
        [_, name] if !name.starts_with(b"-") => {
            let error = inst::set_keymap(name);
            if error < 0 {
                let why: &[u8] = match error {
                    -1 => b"only root can do this",
                    -22 => b"no such layout; there are: es, es-mac, us",
                    _ => b"this is not the console",
                };
                inst::eprint(&[b"loadkeys: ", why, b"\n"].concat());
                return 1;
            }
            let setting = [b"KEYMAP=", *name, b"\n"].concat();
            if !inst::write_file(inst::CONSOLE_SETTINGS, &setting, 0o644) {
                inst::eprint(b"loadkeys: cannot save the layout for the next start\n");
                return 1;
            }
            0
        }
        _ => {
            let _ = sys::write(2, b"usage: loadkeys [es|es-mac|us]\n");
            2
        }
    }
}

ristux_userland::program_main!(main);
