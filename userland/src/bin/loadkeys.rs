//! Shows or changes the keyboard layout, also for the next start.

#![no_std]
#![no_main]

extern crate alloc;
extern crate ristux_userland;

#[path = "../keyboards.rs"]
#[allow(dead_code)]
mod keyboards;

use alloc::vec::Vec;
use ristux_userland::{installer_support as inst, sys};

/// The names of all layouts, in lines that fit on a screen.
fn names() -> Vec<u8> {
    let mut text = b"There are:".to_vec();
    let mut len = text.len();
    for keyboard in &keyboards::KEYBOARDS {
        if len + keyboard.name.len() > 70 {
            text.extend_from_slice(b"\n  ");
            len = 2;
        }
        text.push(b' ');
        text.extend_from_slice(keyboard.name.as_bytes());
        len += keyboard.name.len() + 1;
    }
    text.push(b'\n');
    text
}

fn main(args: &[&[u8]]) -> i32 {
    match args {
        [] | [_] => {
            let Some(name) = inst::keymap() else {
                inst::eprint(b"loadkeys: this is not the console\n");
                return 1;
            };
            inst::print(&[&name[..], b"\n", &names()].concat());
            0
        }
        [_, name] if !name.starts_with(b"-") => {
            let error = inst::set_keymap(name);
            if error < 0 {
                let why: &[u8] = match error {
                    -1 => b"only root can do this",
                    -22 => b"no such layout",
                    _ => b"this is not the console",
                };
                inst::eprint(&[b"loadkeys: ", why, b"\n"].concat());
                if error == -22 {
                    inst::eprint(&names());
                }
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
            let _ = sys::write(2, b"usage: loadkeys [LAYOUT]\n");
            2
        }
    }
}

ristux_userland::program_main!(main);
