//! Writes the time zones of the IANA as `/usr/share/zoneinfo` has them, into a directory. Runs when
//! the images are built.

use std::{env, fs, io, path::Path};

fn main() -> io::Result<()> {
    let directory = env::args_os().nth(1).expect("the name of a directory");
    let directory = Path::new(&directory);
    fs::create_dir_all(directory)?;
    for name in jiff_tzdb::available() {
        let (_, data) = jiff_tzdb::get(name).expect("a zone in the list");
        let path = directory.join(name);
        fs::create_dir_all(path.parent().expect("a directory"))?;
        fs::write(path, data)?;
    }
    fs::write(
        directory.join("tzdata.version"),
        format!("{}\n", jiff_tzdb::VERSION),
    )
}
