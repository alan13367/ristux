//! `zip`, `unzip`, and `zipinfo`, which are one program with several names.

mod create;
mod extract;
mod format;

use std::process::ExitCode;

use ristux_programs::{args, end_with_reader};

fn main() -> ExitCode {
    end_with_reader();
    let called = std::env::args_os().next().unwrap_or_default();
    let called = called.to_string_lossy().into_owned();
    let args = args::all();
    ExitCode::from(match called.rsplit('/').next().unwrap_or_default() {
        "unzip" => extract::unzip(args, false),
        "zipinfo" => extract::unzip(args, true),
        _ => create::zip(args),
    })
}
