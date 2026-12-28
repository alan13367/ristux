//! Makes the small file system in memory that the kernel starts with. The disk image comes from
//! `build_ext2_disk.rs`.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

const MAGIC: &[u8; 8] = b"RITRD001";

fn main() {
    let args: Vec<String> = env::args().collect();
    let [_, output, manifest] = &args[..] else {
        eprintln!("usage: build_rootfs <output-initrd> <manifest>");
        std::process::exit(2);
    };
    let files = read_manifest(Path::new(manifest));

    let mut archive = Vec::new();
    archive.extend_from_slice(MAGIC);
    archive.extend_from_slice(&(files.len() as u32).to_le_bytes());
    archive.extend_from_slice(&0u32.to_le_bytes());
    for (path, data) in &files {
        append_file(&mut archive, path, data);
    }

    let output = PathBuf::from(output);
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).expect("create the directory for the initrd");
    }
    fs::write(output, archive).expect("write the initrd");
}

/// The files that a manifest names with `file PATH SOURCE`, sorted by their paths.
fn read_manifest(manifest_path: &Path) -> Vec<(String, Vec<u8>)> {
    let directory = manifest_path.parent().unwrap_or(Path::new("."));
    let manifest = fs::read_to_string(manifest_path).expect("read the manifest");
    let mut files = Vec::new();
    for (index, line) in manifest.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let ["file", path, source] = parts[..] else {
            panic!("invalid manifest line {}: {}", index + 1, line);
        };
        let source = directory.join(source);
        let data = fs::read(&source)
            .unwrap_or_else(|err| panic!("read {}: {}", source.display(), err));
        files.push((path.to_owned(), data));
    }
    files.sort();
    files
}

fn append_file(archive: &mut Vec<u8>, path: &str, data: &[u8]) {
    archive.extend_from_slice(&(path.len() as u16).to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
    archive.extend_from_slice(path.as_bytes());
    align(archive, 8);
    archive.extend_from_slice(data);
    align(archive, 8);
}

fn align(bytes: &mut Vec<u8>, align: usize) {
    while bytes.len() % align != 0 {
        bytes.push(0);
    }
}
