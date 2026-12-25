//! Builds a disk image with an installed system, the way the installer does it. With `--volume`,
//! it is only the root volume with more room, for a computer that starts from something else.

extern crate alloc;

use std::{
    env,
    fs::{self, File},
    os::unix::fs::FileExt,
    path::Path,
    process,
};

#[path = "../userland/src/disk_install/mod.rs"]
mod disk_install;
use disk_install::Source;

struct ImageFile {
    output: File,
    esp: File,
    root_image: File,
}

impl disk_install::Disk for ImageFile {
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), &'static str> {
        self.output
            .write_all_at(data, offset)
            .map_err(|_| "cannot write to the disk image")
    }

    fn read(&mut self, from: Source, offset: u64, buffer: &mut [u8]) -> Result<(), &'static str> {
        match from {
            Source::Esp => &self.esp,
            Source::Root => &self.root_image,
        }
        .read_exact_at(buffer, offset)
        .map_err(|_| "cannot read an image")
    }

    fn progress(&mut self, _done: u64, _total: u64) {}
}

fn main() {
    let args = env::args().collect::<Vec<_>>();
    if let [_, option, output, bytes, root_image] = args.as_slice()
        && option == "--volume"
    {
        return build_volume(output, bytes.parse().expect("parse size"), root_image);
    }
    let [_, output, disk_bytes, boot_sector, core, esp, root_image] = args.as_slice() else {
        eprintln!(
            "usage: build_vm_disk <output> <disk-bytes> <grub-boot-img> <grub-core-img> <esp-img> <root-img>"
        );
        process::exit(2);
    };
    let output = Path::new(output);
    let disk_bytes = disk_bytes.parse::<u64>().expect("parse disk size");
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent).expect("create VM disk output dir");
    }
    let mut disk = ImageFile {
        output: File::create(output).expect("create VM disk"),
        esp: File::open(esp).expect("open EFI system partition image"),
        root_image: File::open(root_image).expect("open root image"),
    };
    disk.output.set_len(disk_bytes).expect("size VM disk");

    let mut random = [0; disk_install::RANDOM_BYTES];
    std::io::Read::read_exact(
        &mut File::open("/dev/urandom").expect("open /dev/urandom"),
        &mut random,
    )
    .expect("read random bytes");
    let read = |path: &str| fs::read(path).unwrap_or_else(|err| panic!("read {path}: {err}"));
    let images = disk_install::BootImages {
        bios_boot_sector: &read(boot_sector),
        bios_core: &read(core),
        esp_bytes: fs::metadata(esp).expect("stat EFI image").len(),
    };
    check(disk_install::install(&mut disk, disk_bytes, &images, &random));
}

fn build_volume(output: &str, bytes: u64, root_image: &str) {
    let root_image = File::open(root_image).expect("open root image");
    let mut disk = ImageFile {
        output: File::create(output).expect("create volume"),
        esp: root_image.try_clone().expect("open root image twice"),
        root_image,
    };
    disk.output.set_len(bytes).expect("size volume");
    // The number is only there to tell volumes on the same computer apart.
    let volume = disk_install::ext2::Image::open(&mut disk, bytes);
    check(volume.and_then(|mut volume| volume.copy_to(&mut disk, 0, [0; 16])));
}

fn check<T>(result: Result<T, &'static str>) {
    if let Err(message) = result {
        eprintln!("build_vm_disk: {message}");
        process::exit(1);
    }
}
