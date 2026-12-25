//! Where the systems come from. Each place says over HTTPS what the archive has to be.

use std::{
    ffi::OsStr,
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    process::Command,
};

use ristux_programs::describe;
use serde_json::Value;

use super::{Result, output};

const ALPINE: &str = "https://dl-cdn.alpinelinux.org/alpine/latest-stable/releases/x86_64";
/// The images of the Debian project for containers, which are the smallest ones.
const DEBIAN: &str = "https://raw.githubusercontent.com/debuerreotype/docker-debian-artifacts/\
                      dist-amd64/stable/slim/oci";

struct Archive {
    address: String,
    sha256: String,
}

/// Gets an archive with all files of a system, and puts it into a directory.
pub fn get(name: &str, dir: &Path) -> Result<PathBuf> {
    let archive = match name {
        "alpine" => {
            let text = text(&format!("{ALPINE}/latest-releases.yaml"))?;
            find_alpine(&text).ok_or("the list of Alpine has no small system")?
        }
        "debian" => find_debian()?,
        _ => {
            return Err(format!(
                "nobody knows where to get '{name}'. Known are alpine and debian, and others \
                 need --from=ARCHIVE"
            ));
        }
    };
    // Not a name that a system has at its top, where the files go afterwards.
    let place = dir.join(".archive");
    println!("Getting {}", archive.address);
    let shows = if io::stderr().is_terminal() {
        "-#"
    } else {
        "-sS"
    };
    let mut command = Command::new("/bin/curl");
    command
        .args(["-fL", "--retry", "3", shows, "-o"])
        .arg(&place);
    let status = command.arg(&archive.address).status();
    let status = status.map_err(|err| format!("curl: {}", describe(&err)))?;
    if !status.success() {
        return Err("the archive could not be loaded".into());
    }
    let sum = output("/bin/sha256sum", &[place.as_os_str()])?;
    if sum.split_whitespace().next() != Some(&*archive.sha256) {
        let _ = fs::remove_file(&place);
        return Err("the archive is damaged, or not the one that was announced".into());
    }
    Ok(place)
}

fn text(address: &str) -> Result<String> {
    let args = ["-fsSL", "--retry", "3", address].map(OsStr::new);
    output("/bin/curl", &args)
}

fn is_sum(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The list has an entry for each kind of system, with lines such as `  file: "name"`.
fn find_alpine(list: &str) -> Option<Archive> {
    let mut entries = list.split("\n-");
    entries.find_map(|entry| {
        let value = |name: &str| {
            let mut lines = entry.lines();
            let found = lines.find_map(|line| line.trim().strip_prefix(name)?.strip_prefix(':'));
            found.map(|value| value.trim().trim_matches('"'))
        };
        let is_right = value("flavor")? == "alpine-minirootfs";
        let (file, sha256) = (value("file")?, value("sha256")?);
        (is_right && is_sum(sha256) && !file.contains('/')).then(|| Archive {
            address: format!("{ALPINE}/{file}"),
            sha256: sha256.into(),
        })
    })
}

/// The first file says which one describes the image, and that which one has the files.
fn find_debian() -> Result<Archive> {
    let read = |file: &str| -> Result<Value> {
        let text = text(&format!("{DEBIAN}/{file}"))?;
        serde_json::from_str(&text).map_err(|err| format!("{file} of Debian: {err}"))
    };
    let image = read("blobs/image-manifest.json")?;
    let sha256 = layer(&image).ok_or("the description of Debian has another form")?;
    Ok(Archive {
        address: format!("{DEBIAN}/blobs/rootfs.tar.gz"),
        sha256,
    })
}

/// The sum of the only layer of an image.
fn layer(image: &Value) -> Option<String> {
    let [layer] = &image["layers"].as_array()?[..] else {
        return None;
    };
    let sum = layer["digest"].as_str()?.strip_prefix("sha256:")?;
    is_sum(sum).then(|| sum.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUM: &str = "3b4e7de172e5f8062a9cf820ed33e8d748bf01813c91dfb6e056b0f021cefcb7";

    #[test]
    fn list_of_alpine() {
        let entry = |flavor: &str, file: &str, sum: &str| {
            format!("-\n  title: \"x\"\n  flavor: {flavor}\n  file: {file}\n  sha256: {sum}\n")
        };
        let list = format!(
            "---\n{}{}",
            entry("alpine-virt", "a.iso", SUM),
            entry("alpine-minirootfs", "b.tar.gz", SUM)
        );
        let found = find_alpine(&list).unwrap();
        assert_eq!(found.address, format!("{ALPINE}/b.tar.gz"));
        assert_eq!(found.sha256, SUM);
        for bad in [
            entry("alpine-minirootfs", "b.tar.gz", "12"),
            entry("alpine-minirootfs", "../b.tar.gz", SUM),
            entry("alpine-virt", "b.tar.gz", SUM),
            String::new(),
        ] {
            assert!(find_alpine(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn image_of_debian() {
        let image = |layers: &str| serde_json::from_str(&format!("{{\"layers\":{layers}}}"));
        let one = format!("{{\"digest\":\"sha256:{SUM}\"}}");
        let found = |layers: String| layer(&image(&layers).unwrap());
        assert_eq!(found(format!("[{one}]")).as_deref(), Some(SUM));
        assert_eq!(found(format!("[{one},{one}]")), None);
        assert_eq!(found("[{\"digest\":\"sha256:../x\"}]".into()), None);
        assert_eq!(found("7".into()), None);
    }
}
