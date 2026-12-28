CARGO ?= cargo
RUSTC ?= rustc
HOST_TOOL_RUSTFLAGS ?= -O --edition 2024
RUST_VERSION := $(shell cat toolchain/rust-version)
export RISTUX_RUST_VERSION := $(RUST_VERSION)
GRUB_FILE ?= $(shell command -v grub-file 2>/dev/null || command -v i686-elf-grub-file 2>/dev/null || command -v x86_64-elf-grub-file 2>/dev/null || printf grub-file)
GRUB_MKRESCUE ?= $(shell command -v grub-mkrescue 2>/dev/null || command -v i686-elf-grub-mkrescue 2>/dev/null || command -v x86_64-elf-grub-mkrescue 2>/dev/null || printf grub-mkrescue)
GRUB_MKIMAGE ?= $(shell command -v grub-mkimage 2>/dev/null || command -v i686-elf-grub-mkimage 2>/dev/null || command -v x86_64-elf-grub-mkimage 2>/dev/null || printf grub-mkimage)
GRUB_BIOS_DIR ?= $(shell for d in /usr/lib/grub/i386-pc /usr/local/lib/grub/i386-pc /opt/homebrew/lib/grub/i386-pc $$(find /opt/homebrew/Cellar -path '*/lib/*/grub/i386-pc' -type d 2>/dev/null | sort -r); do if test -f "$$d/boot.img"; then printf '%s' "$$d"; break; fi; done)
QEMU_IMG ?= qemu-img
QEMU ?= qemu-system-x86_64
QEMU_FLAGS ?= -m 2048M -smp 4 -cpu max
QEMU_DISPLAY ?= $(shell if $(QEMU) -display help 2>/dev/null | grep -qx cocoa; then printf '%s' '-display cocoa,zoom-to-fit=on'; fi)
QEMU_KEYMAP ?= es
QEMU_WINDOW_BOUNDS ?= 80,80,1360,820
QEMU_WINDOW_TITLE ?= Ristux
INSTALLED_DISK ?= build/installed/ristux.raw

TARGET := x86_64-unknown-none
KERNEL_NAME := ristux-kernel
# `checked` for checks, with errors where numbers overflow. Images for people have `release`.
KERNEL_PROFILE ?= release
KERNEL_ELF := target/$(TARGET)/$(KERNEL_PROFILE)/$(KERNEL_NAME)
ISO_DIR := iso
ISO_KERNEL := $(ISO_DIR)/boot/ristux.elf
ISO_INITRD := $(ISO_DIR)/boot/initrd.bin
ISO_IMAGE := build/ristux.iso
RUN_ISO_DIR := build/run-iso
RUN_ISO_IMAGE := build/ristux-run.iso
DISK_IMAGE := build/disk.img
# The same system with more room, for `make run`. Changes to it stay until the system is built again.
RUN_DISK_IMAGE := build/ristux-run.img
RUN_DISK_SIZE ?= 17179869184
INSTALLER_ISO_DIR := build/installer-iso
HOST_PKG := build/host/pkg
PACKAGES_LIST := build/packages-for-release/packages.json
LIVE_IMAGE := build/installer/root.img
# The same, packed for the boot loader, which puts all of it into memory.
PACKED_IMAGE := build/installer/root.pack
IMAGE_PACKER := build/pack_image
INSTALLER_ISO_IMAGE := build/ristux-installer.iso
INSTALLED_GRUB_CFG := build/install/grub.cfg
INSTALLED_BOOT_INITRD := build/install/boot-initrd.bin
INSTALLER_GRUB_CFG := build/installer/grub.cfg
GRUB_BOOT_IMG := build/grub/boot.img
GRUB_CORE_IMG := build/grub/core.img
GRUB_EMBEDDED_CFG := build/grub/embedded.cfg
ESP_IMAGE := build/grub/esp.img
# UEFI modules of GRUB; Homebrew has them in x86_64-elf-grub.
GRUB_EFI_DIR ?= $(shell for d in /usr/lib/grub/x86_64-efi /usr/local/lib/grub/x86_64-efi $$(find /opt/homebrew/Cellar /usr/local/Cellar -path '*/grub/x86_64-efi' -type d 2>/dev/null | sort -r); do if test -f "$$d/multiboot2.mod"; then printf '%s' "$$d"; break; fi; done)
USB_IMAGE := build/ristux-usb.img
VM_DISK_SIZE ?= 4294967296
VM_BLANK_IMAGE := build/ristux-blank.raw
VM_IMAGE := build/ristux-vm.raw
VM_QCOW2_IMAGE := build/ristux-vm.qcow2
# The files below some directories, without what tests, editors, and Finder leave there: a rebuild of
# Cargo or of all programs because of those would take minutes.
sources = $(shell find $(1) -type f -not -path '*/target/*' -not -name .DS_Store $(2) 2>/dev/null)
USERLAND_RS_TARGET := x86_64-unknown-none
USERLAND_RS_OUT := userland/target/$(USERLAND_RS_TARGET)/release
USERLAND_RS_SRC := \
	Makefile \
	userland/Cargo.toml \
	userland/.cargo/config.toml \
	userland/linker.ld \
	$(wildcard userland/src/*.rs) \
	$(wildcard userland/src/bin/*.rs) \
	targets/x86_64-unknown-ristux.json
USERLAND_RS_BINS := init loadkeys login seat fdisk fs_check disk_check fat_check perm_check proc_check sandbox_check filter_check trace_check ipc_check tty_check input_check display_check gpu_check wifi_check sound_check net_check ipv6_check mem_check sys_check break_check su sudo passwd newgrp pty_shell_check edit pkgconf ristux_ld
USERLAND_RS_STAMP := build/userland/.rust-stamp
ROOTFS_BUILDER := build/build_rootfs
EXT2_DISK_BUILDER := build/build_ext2_disk
VM_DISK_BUILDER := build/build_vm_disk
PACKAGE_TAR_BUILDER := build/build_package_tar
ROOTFS_MANIFEST := rootfs/manifest.txt
LIVE_ROOTFS_MANIFEST := rootfs/live-manifest.txt
INSTALLED_BOOT_INITRD_MANIFEST := rootfs/installed-boot-manifest.txt
ROOTFS_BASE_PACKAGE_DIR := rootfs/packages/base-files
ROOTFS_BASE_PACKAGE_INPUTS := $(sort $(call sources,$(ROOTFS_BASE_PACKAGE_DIR)))
ROOTFS_BASE_PACKAGE_TAR := build/packages/base-files.tar
ROOTFS_BASE_PACKAGE_ARCHIVE := build/packages/base-files.tar.gz
ROOTFS_GZIP_TESTDATA_SOURCE := rootfs/testdata/gzip-dynamic.txt
ROOTFS_GZIP_TESTDATA_ARCHIVE := build/testdata/gzip-dynamic.txt.gz
ROOTFS_SOURCEPKG_DIR := rootfs/testdata/sourcepkg
ROOTFS_SOURCEPKG_INPUTS := $(sort $(call sources,$(ROOTFS_SOURCEPKG_DIR)))
ROOTFS_TESTDATA_INPUTS := $(sort $(call sources,rootfs/testdata))
ROOTFS_SOURCEPKG_TAR := build/testdata/ristuxpkg-0.1.tar
ROOTFS_SOURCEPKG_ARCHIVE := build/testdata/ristuxpkg-0.1.tar.gz
ROOTFS_CARGO_GIT_FIXTURE_DIR := build/testdata/cargo-git-dependency
ROOTFS_CARGO_GIT_FIXTURE_STAMP := build/testdata/cargo-git-dependency.stamp
ROOTFS_CARGO_GIT_FIXTURE_TAR := build/testdata/cargo-git-dependency.tar
ROOTFS_CARGO_GIT_FIXTURE_ARCHIVE := build/testdata/cargo-git-dependency.tar.gz
RUST_STD_PROBE_ELF := build/userland/std_probe
RUST_STD_CHECK_ELF := build/userland/std_check
# The compiler inside Ristux, which is also rustdoc, and Cargo.
RUSTC_PROGRAM := build/official-rust/bin/rustc
CARGO_PROGRAM := build/official-rust/bin/cargo
# The changed source of the library, and the linker for this computer.
RUST_STAMP := build/rust.stamp
RUST_OVERLAY_TREE := toolchain/rust-overlay
RUST_MANIFEST_TEMPLATE := rootfs/usr/lib/rustlib/ristux-rust-manifest.toml.in
RUST_MANIFEST := build/ristux-rust-manifest.toml
# What std is built from. The probes are only built with it.
RUST_OVERLAY_INPUTS := $(call sources,$(RUST_OVERLAY_TREE),-not -path '*/probe/*' -not -name '*.md') scripts/lib/ristux_libc_patch.py scripts/lib/ristux_std_patch.py scripts/lib/ristux_vendor.py
CARGO_INPUTS := scripts/build_cargo.sh scripts/lib/ristux_cargo_patch.py $(call sources,toolchain/cargo programs/http,-not -path 'toolchain/cargo/*/Cargo.lock')
# The standard library for the programs that come with the system.
RISTUX_STD_DIR := build/ristux-std
RISTUX_STD_STAMP := build/ristux-std.stamp
# The one for programs that are compiled inside Ristux, and for the compiler.
RUST_SYSROOT_DIR := build/rust-sysroot
RUST_SYSROOT_STAMP := build/rust-sysroot.stamp
PROGRAMS_STAMP := build/programs.stamp
# How they are compiled. `full` looks at each program as a whole, which makes it smaller and takes
# most of the time, above all for `git`. `quick` leaves that out. What people get is always `full`:
# these goals choose it, and OPTIMIZE=full does it for others.
GOALS_FOR_PEOPLE := usb-image installer-iso vm-image vm-qcow2 packages release check-updates \
	$(VM_IMAGE) $(LIVE_IMAGE) $(PACKED_IMAGE) $(PACKAGES_LIST)
OPTIMIZE ?= $(if $(filter $(GOALS_FOR_PEOPLE),$(MAKECMDGOALS)),full,quick)
ifeq ($(filter quick full,$(OPTIMIZE)),)
$(error OPTIMIZE is quick or full, and not $(OPTIMIZE))
endif
PROGRAMS_OPTIMIZE := build/programs/optimize
# Each has a directory of its own, so that going back and forth compiles only what is new.
PROGRAMS_TARGET_full := build/programs/target
PROGRAMS_TARGET_quick := build/programs/target-quick
PROGRAMS_SETTINGS_quick := CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
PROGRAMS_INPUTS := userland/src/keyboards.rs $(call sources,programs fat foreign keyboard monitor partitions terminal wireless userland/src/disk_install)
PORTS_STAMP := build/ports.stamp
PORTS_INPUTS := $(call sources,toolchain/ports programs/regex)
FOR_RISTUX_INPUTS := scripts/build_for_ristux.sh userland/src/bin/ristux_ld.rs scripts/drop_stale_rust_target.sh scripts/lib/ristux_rustc.sh scripts/lib/no_c.sh
CA_CERTIFICATES := build/ca-certificates.crt
TIME_ZONES := build/zoneinfo
TIME_ZONES_STAMP := build/zoneinfo.stamp
# Those of the desktop, and what they come from.
FONTS := build/fonts
FONTS_STAMP := build/fonts.stamp
FIRMWARE := build/firmware
FIRMWARE_STAMP := build/firmware.stamp
PYTHON := build/python
PYTHON_STAMP := build/python.stamp
# Firefox in a small system for Linux. Ristux itself gets and installs it, in a virtual machine.
FIREFOX := build/firefox
FIREFOX_SYSTEM := $(FIREFOX)/system.tar.gz
FIREFOX_MANIFEST := rootfs/firefox-manifest.txt
# How Cargo talks to other computers with Git.
ROOTFS_INPUTS := $(ROOTFS_MANIFEST) $(wildcard rootfs/etc/* rootfs/share/* rootfs/share/tools/* rootfs/share/systemd/* rootfs/share/ssh/* rootfs/share/licenses/* docs/*.md) rootfs/usr/lib/pkgconfig/ristux.pc $(RUST_MANIFEST) toolchain/rust-version $(ROOTFS_TESTDATA_INPUTS) targets/x86_64-unknown-ristux.json $(ROOTFS_BASE_PACKAGE_ARCHIVE) $(ROOTFS_GZIP_TESTDATA_ARCHIVE) $(ROOTFS_SOURCEPKG_ARCHIVE) $(ROOTFS_CARGO_GIT_FIXTURE_ARCHIVE) $(RUSTC_PROGRAM) $(CARGO_PROGRAM) $(RUST_STD_PROBE_ELF) $(RUST_STD_CHECK_ELF) $(RUST_SYSROOT_STAMP) $(RUST_OVERLAY_INPUTS) $(PROGRAMS_STAMP) $(PORTS_STAMP) $(CA_CERTIFICATES) $(TIME_ZONES_STAMP) $(FONTS_STAMP) $(FIRMWARE_STAMP) $(PYTHON_STAMP)

# What the image has besides Firefox.
BASE_INPUTS = $(ISO_KERNEL) $(USERLAND_RS_STAMP) $(INSTALLED_BOOT_INITRD) $(EXT2_DISK_BUILDER) $(INSTALLED_GRUB_CFG) $(ROOTFS_MANIFEST) rootfs/release $(ROOTFS_INPUTS)

.PHONY: all host-pkg packages release check-updates programs ports update-port update-firefox build FORCE check-rust-version rootfs disk check-multiboot iso run-iso installer-iso usb-image vm-blank vm-image vm-qcow2 run run-installed run-headless run-ssh smoke quick quick-% unit-tests rustc cargo debug test clean

all: build

# The host toolchain and the in-OS compiler must be the same stable release.
check-rust-version:
	@grep -qx 'channel = "$(RUST_VERSION)"' rust-toolchain.toml || { \
		echo "rust-toolchain.toml does not pin toolchain/rust-version ($(RUST_VERSION))" >&2; exit 1; }

build: check-rust-version
	$(CARGO) build --profile $(KERNEL_PROFILE)

# Cargo always looks for changes. Without any, the file stays as it is, and so do the images.
$(ISO_KERNEL): build
	@cmp -s $(KERNEL_ELF) $@ || { echo "cp $(KERNEL_ELF) $@"; cp $(KERNEL_ELF) $@; }

$(USERLAND_RS_STAMP): $(USERLAND_RS_SRC) toolchain/rust-version
	mkdir -p build/userland
	cd userland && $(CARGO) build --release
	@for bin in $(USERLAND_RS_BINS); do \
		cp $(USERLAND_RS_OUT)/$$bin build/userland/$$bin.elf; \
	done
	touch $@

$(RUST_MANIFEST): $(RUST_MANIFEST_TEMPLATE) toolchain/rust-version
	mkdir -p $(dir $@)
	sed 's/@RUST_VERSION@/$(RUST_VERSION)/g' $< > $@

$(RUST_STAMP): scripts/prepare_rust.sh toolchain/rust-version userland/src/bin/ristux_ld.rs $(RUST_OVERLAY_INPUTS)
	scripts/prepare_rust.sh
	touch $@

$(RISTUX_STD_STAMP): scripts/build_ristux_std.sh targets/x86_64-unknown-ristux.json $(RUST_STAMP)
	scripts/build_ristux_std.sh $(RISTUX_STD_DIR)
	touch $@

$(RUST_SYSROOT_STAMP): scripts/build_ristux_std.sh targets/x86_64-unknown-ristux.json $(RUST_STAMP)
	scripts/build_ristux_std.sh $(RUST_SYSROOT_DIR) unwind
	touch $@

$(RUST_STD_PROBE_ELF): $(RUST_OVERLAY_TREE)/probe/main.rs scripts/build_probe.sh $(RUST_SYSROOT_STAMP)
	scripts/build_probe.sh $< $@

$(RUST_STD_CHECK_ELF): $(RUST_OVERLAY_TREE)/probe/std_check.rs $(RUST_OVERLAY_TREE)/probe/bytes_check.rs scripts/build_probe.sh $(RUST_SYSROOT_STAMP)
	scripts/build_probe.sh $< $@

$(RUSTC_PROGRAM): scripts/build_rustc.sh scripts/lib/ristux_rustc_patch.py scripts/lib/ristux_vendor.py $(RUST_OVERLAY_INPUTS) $(FOR_RISTUX_INPUTS) $(RUST_SYSROOT_STAMP)
	RISTUX_STD_DIR=$(RUST_SYSROOT_DIR) scripts/build_rustc.sh build/rustc $(dir $@)
	touch $@

$(CARGO_PROGRAM): $(CARGO_INPUTS) $(FOR_RISTUX_INPUTS) $(RISTUX_STD_STAMP)
	scripts/build_cargo.sh build/cargo $(dir $@)
	touch $@

rustc: $(RUSTC_PROGRAM)

cargo: $(CARGO_PROGRAM)

# Says how the programs that are there were compiled, and is only written when that changes.
$(PROGRAMS_OPTIMIZE): FORCE
	@mkdir -p $(@D)
	@echo $(OPTIMIZE) | cmp -s - $@ || echo $(OPTIMIZE) > $@

FORCE:

$(PROGRAMS_STAMP): $(PROGRAMS_INPUTS) $(PROGRAMS_OPTIMIZE) $(FOR_RISTUX_INPUTS) $(RISTUX_STD_STAMP)
	$(PROGRAMS_SETTINGS_$(OPTIMIZE)) scripts/build_for_ristux.sh programs $(PROGRAMS_TARGET_$(OPTIMIZE)) build/programs/out --workspace --bins
	touch $@

programs: $(PROGRAMS_STAMP)

$(PORTS_STAMP): scripts/build_ports.sh $(PORTS_INPUTS) $(FOR_RISTUX_INPUTS) $(RISTUX_STD_STAMP)
	scripts/build_ports.sh build/ports/out
	touch $@

ports: $(PORTS_STAMP)

# Takes the newest version of a port, or VERSION, and tests it.
update-port:
	scripts/update_port.sh "$(NAME)" $(VERSION)
	$(MAKE) disk iso
	scripts/quick_fixture.sh commands
	if [ "$(NAME)" = yawl ]; then scripts/quick_fixture.sh yawl; fi

$(CA_CERTIFICATES): programs/examples/ca_certificates.rs programs/Cargo.lock
	mkdir -p $(@D)
	$(CARGO) run --quiet --locked --release --manifest-path programs/Cargo.toml --target-dir build/programs/host \
		--target "$$($(RUSTC) --print host-tuple)" --example ca_certificates > $@.part
	mv $@.part $@

$(TIME_ZONES_STAMP): programs/examples/time_zones.rs programs/Cargo.lock
	mkdir -p $(@D)
	$(CARGO) run --quiet --locked --release --manifest-path programs/Cargo.toml --target-dir build/programs/host \
		--target "$$($(RUSTC) --print host-tuple)" --example time_zones $(TIME_ZONES)
	touch $@

$(PYTHON_STAMP): scripts/fetch_python.sh
	scripts/fetch_python.sh $(PYTHON)
	touch $@

# What the machine needs is needed for the image anyway, but newer files there are no reason to get
# Firefox again. `make update-firefox` does that.
$(FIREFOX_SYSTEM): scripts/build_firefox.sh | $(BASE_INPUTS) $(ISO_INITRD) $(VM_DISK_BUILDER)
	mkdir -p $(FIREFOX)
	$(EXT2_DISK_BUILDER) $(FIREFOX)/base.img $(ROOTFS_MANIFEST) $(ISO_KERNEL) $(INSTALLED_BOOT_INITRD) $(INSTALLED_GRUB_CFG)
	$(GRUB_MKRESCUE) -o $(FIREFOX)/ristux.iso $(ISO_DIR)
	QEMU="$(QEMU)" scripts/build_firefox.sh $(FIREFOX) $(VM_DISK_BUILDER)

update-firefox:
	rm -f $(FIREFOX_SYSTEM)
	$(MAKE) $(FIREFOX_SYSTEM)

$(FONTS_STAMP): scripts/fetch_fonts.sh
	scripts/fetch_fonts.sh $(FONTS)
	touch $@

$(FIRMWARE_STAMP): scripts/fetch_firmware.sh
	scripts/fetch_firmware.sh $(FIRMWARE)
	touch $@


$(ROOTFS_BUILDER): tools/build_rootfs.rs Makefile
	mkdir -p build
	$(RUSTC) $(HOST_TOOL_RUSTFLAGS) $< -o $@

$(EXT2_DISK_BUILDER): tools/build_ext2_disk.rs tools/packages.rs tools/package_archive.rs tools/manifest_vars.rs Makefile
	mkdir -p build
	$(RUSTC) $(HOST_TOOL_RUSTFLAGS) $< -o $@

$(VM_DISK_BUILDER): tools/build_vm_disk.rs partitions/src/table.rs $(wildcard userland/src/disk_install/*.rs) Makefile
	mkdir -p build
	$(RUSTC) $(HOST_TOOL_RUSTFLAGS) $< -o $@

$(PACKAGE_TAR_BUILDER): tools/build_package_tar.rs Makefile
	mkdir -p build
	$(RUSTC) $(HOST_TOOL_RUSTFLAGS) $< -o $@

$(ROOTFS_BASE_PACKAGE_TAR): $(PACKAGE_TAR_BUILDER) $(ROOTFS_BASE_PACKAGE_INPUTS)
	mkdir -p build/packages
	$(PACKAGE_TAR_BUILDER) $@ $(ROOTFS_BASE_PACKAGE_DIR)

$(ROOTFS_BASE_PACKAGE_ARCHIVE): $(ROOTFS_BASE_PACKAGE_TAR)
	gzip -n -c $< > $@

$(ROOTFS_GZIP_TESTDATA_ARCHIVE): $(ROOTFS_GZIP_TESTDATA_SOURCE)
	mkdir -p build/testdata
	gzip -n -c $< > $@

$(ROOTFS_SOURCEPKG_TAR): $(PACKAGE_TAR_BUILDER) $(ROOTFS_SOURCEPKG_INPUTS)
	mkdir -p build/testdata
	$(PACKAGE_TAR_BUILDER) $@ $(ROOTFS_SOURCEPKG_DIR)

$(ROOTFS_SOURCEPKG_ARCHIVE): $(ROOTFS_SOURCEPKG_TAR)
	gzip -n -c $< > $@

$(ROOTFS_CARGO_GIT_FIXTURE_STAMP): scripts/build_cargo_git_fixture.sh rootfs/testdata/cargo-git-dependency/Cargo.toml rootfs/testdata/cargo-git-dependency/src/lib.rs
	mkdir -p build/testdata
	scripts/build_cargo_git_fixture.sh $(ROOTFS_CARGO_GIT_FIXTURE_DIR)
	touch $@

$(ROOTFS_CARGO_GIT_FIXTURE_TAR): $(PACKAGE_TAR_BUILDER) $(ROOTFS_CARGO_GIT_FIXTURE_STAMP)
	$(PACKAGE_TAR_BUILDER) $@ $(ROOTFS_CARGO_GIT_FIXTURE_DIR)

$(ROOTFS_CARGO_GIT_FIXTURE_ARCHIVE): $(ROOTFS_CARGO_GIT_FIXTURE_TAR)
	gzip -n -c $< > $@

# The system is on the disk. The initrd only has to be there, as on an installed system.
$(ISO_INITRD): $(INSTALLED_BOOT_INITRD)
	cp $< $@

$(INSTALLED_GRUB_CFG): rootfs/grub.cfg
	mkdir -p $(@D)
	cp rootfs/grub.cfg $@

$(INSTALLED_BOOT_INITRD): $(ROOTFS_BUILDER) $(INSTALLED_BOOT_INITRD_MANIFEST) $(PROGRAMS_STAMP)
	mkdir -p $(@D)
	$(ROOTFS_BUILDER) $@ $(INSTALLED_BOOT_INITRD_MANIFEST)

$(DISK_IMAGE): $(BASE_INPUTS) $(FIREFOX_SYSTEM) $(FIREFOX_MANIFEST) rootfs/share/firefox/policies.json
	$(EXT2_DISK_BUILDER) $(DISK_IMAGE) $(ROOTFS_MANIFEST) $(ISO_KERNEL) $(INSTALLED_BOOT_INITRD) $(INSTALLED_GRUB_CFG) $(FIREFOX_MANIFEST)

disk rootfs: $(DISK_IMAGE)

# `pkg` for this computer, which makes the files for a server (docs/updates.md).
$(HOST_PKG): $(PROGRAMS_INPUTS)
	mkdir -p $(@D)
	$(CARGO) build --quiet --locked --release --manifest-path programs/Cargo.toml --target-dir build/programs/host \
		--target "$$($(RUSTC) --print host-tuple)" --bin pkg
	cp "build/programs/host/$$($(RUSTC) --print host-tuple)/release/pkg" $@

host-pkg: $(HOST_PKG)

# What a server for updates needs: an archive for each package, and their list.
$(PACKAGES_LIST): $(DISK_IMAGE)
	mkdir -p $(@D)
	RISTUX_PACKAGES_DIR=$(@D) $(EXT2_DISK_BUILDER) /dev/null $(ROOTFS_MANIFEST) $(ISO_KERNEL) $(INSTALLED_BOOT_INITRD) $(INSTALLED_GRUB_CFG)

packages: $(PACKAGES_LIST)

# Signs the packages with KEY, for the server that /etc/ristux/updates.conf names.
release: $(HOST_PKG) $(PACKAGES_LIST)
	@test -n "$(KEY)" || { echo "make release needs KEY=FILE; '$(HOST_PKG) key FILE' makes one" >&2; exit 1; }
	$(HOST_PKG) release --key="$(KEY)" --from=$(dir $(PACKAGES_LIST)) --output=build/release --date=$$(date +%Y-%m-%d)

check-updates: $(HOST_PKG) $(PACKAGES_LIST) $(VM_IMAGE)
	printf '%s\n' good bad | xargs -P 2 -I{} scripts/check_updates.py {} $(VM_IMAGE) $(dir $(PACKAGES_LIST)) $(HOST_PKG)

$(RUN_DISK_IMAGE): $(VM_DISK_BUILDER) $(DISK_IMAGE)
	$(VM_DISK_BUILDER) --volume $@ $(RUN_DISK_SIZE) $(DISK_IMAGE)

$(GRUB_BOOT_IMG):
	@test -n "$(GRUB_BIOS_DIR)" || { echo "GRUB i386-pc boot.img not found; set GRUB_BIOS_DIR" >&2; exit 1; }
	mkdir -p $(@D)
	cp "$(GRUB_BIOS_DIR)/boot.img" $@

# GRUB on an installed disk: finds the root partition, the third of the disk that
# GRUB itself came from, and reads the menu there.
$(GRUB_EMBEDDED_CFG): Makefile
	mkdir -p $(@D)
	printf '%s\n' \
	  "regexp --set=1:boot_disk '^([^,]*)' \$$root" \
	  'set root=$$boot_disk,gpt3' \
	  'probe --set=ristux_root --part-uuid $$root' \
	  'export ristux_root' \
	  'configfile /boot/grub/grub.cfg' > $@

$(GRUB_CORE_IMG): $(GRUB_EMBEDDED_CFG)
	mkdir -p $(@D)
	$(GRUB_MKIMAGE) -O i386-pc -o $@ -p /boot/grub -c $(GRUB_EMBEDDED_CFG) biosdisk part_gpt ext2 regexp probe multiboot2 normal configfile echo test loadenv sleep keystatus

$(ESP_IMAGE): scripts/build_esp_image.sh
	GRUB_MKIMAGE="$(GRUB_MKIMAGE)" GRUB_EFI_DIR="$(GRUB_EFI_DIR)" scripts/build_esp_image.sh $@

# The system on installation media, which also has GRUB for the disks.
$(LIVE_IMAGE): $(DISK_IMAGE) $(LIVE_ROOTFS_MANIFEST) $(GRUB_BOOT_IMG) $(GRUB_CORE_IMG) $(ESP_IMAGE)
	mkdir -p $(@D)
	$(EXT2_DISK_BUILDER) $@ $(ROOTFS_MANIFEST) $(ISO_KERNEL) $(INSTALLED_BOOT_INITRD) $(INSTALLED_GRUB_CFG) $(FIREFOX_MANIFEST) $(LIVE_ROOTFS_MANIFEST)

$(IMAGE_PACKER): tools/pack_image.rs kernel/src/storage/packed.rs Makefile
	mkdir -p build
	$(RUSTC) $(HOST_TOOL_RUSTFLAGS) $< -o $@

$(PACKED_IMAGE): $(IMAGE_PACKER) $(LIVE_IMAGE)
	$(IMAGE_PACKER) $(LIVE_IMAGE) $@

$(INSTALLER_GRUB_CFG): Makefile
	mkdir -p $(@D)
	printf '%s\n' \
	  'set timeout=0' \
	  'set default=0' \
	  'terminal_output console' \
	  '' \
	  'menuentry "Ristux" {' \
	  '    echo "Loading Ristux into memory..."' \
	  '    multiboot2 /boot/ristux.elf ristux.mode=live' \
	  '    module2 /boot/initrd.bin initrd' \
	  '    module2 /boot/root.pack rootdisk' \
	  '}' > $@

check-multiboot: $(ISO_KERNEL)
	$(GRUB_FILE) --is-x86-multiboot2 $(ISO_KERNEL)

iso: check-multiboot $(ISO_IMAGE) $(DISK_IMAGE)

$(ISO_IMAGE): $(ISO_KERNEL) $(ISO_INITRD) $(ISO_DIR)/boot/grub/grub.cfg
	mkdir -p $(@D)
	$(GRUB_MKRESCUE) -o $@ $(ISO_DIR)

# The one above is for tests, and writes all keys to the serial port, with passwords. This one is
# for people.
run-iso: check-multiboot $(ISO_INITRD) $(DISK_IMAGE)
	mkdir -p $(RUN_ISO_DIR)/boot/grub
	cp $(ISO_KERNEL) $(ISO_INITRD) $(RUN_ISO_DIR)/boot/
	sed 's/ log=input//' $(ISO_DIR)/boot/grub/grub.cfg > $(RUN_ISO_DIR)/boot/grub/grub.cfg
	$(GRUB_MKRESCUE) -o $(RUN_ISO_IMAGE) $(RUN_ISO_DIR)

installer-iso: check-multiboot $(INSTALLED_BOOT_INITRD) $(INSTALLER_GRUB_CFG) $(PACKED_IMAGE)
	rm -rf $(INSTALLER_ISO_DIR)
	mkdir -p $(INSTALLER_ISO_DIR)/boot/grub
	cp $(ISO_KERNEL) $(INSTALLER_ISO_DIR)/boot/ristux.elf
	cp $(INSTALLED_BOOT_INITRD) $(INSTALLER_ISO_DIR)/boot/initrd.bin
	cp $(PACKED_IMAGE) $(INSTALLER_ISO_DIR)/boot/root.pack
	cp $(INSTALLER_GRUB_CFG) $(INSTALLER_ISO_DIR)/boot/grub/grub.cfg
	$(GRUB_MKRESCUE) -o $(INSTALLER_ISO_IMAGE) $(INSTALLER_ISO_DIR)

usb-image: check-multiboot $(INSTALLED_BOOT_INITRD) $(PACKED_IMAGE)
	GRUB_MKIMAGE="$(GRUB_MKIMAGE)" GRUB_EFI_DIR="$(GRUB_EFI_DIR)" scripts/build_usb_image.sh $(USB_IMAGE) $(ISO_KERNEL) $(INSTALLED_BOOT_INITRD) $(PACKED_IMAGE)

vm-blank:
	mkdir -p build
	dd if=/dev/zero of=$(VM_BLANK_IMAGE) bs=1m count=0 seek=$$(($(VM_DISK_SIZE) / 1048576))

$(VM_IMAGE): $(VM_DISK_BUILDER) $(GRUB_BOOT_IMG) $(GRUB_CORE_IMG) $(ESP_IMAGE) $(DISK_IMAGE)
	$(VM_DISK_BUILDER) $@ $(VM_DISK_SIZE) $(GRUB_BOOT_IMG) $(GRUB_CORE_IMG) $(ESP_IMAGE) $(DISK_IMAGE)

vm-image: $(VM_IMAGE)

vm-qcow2: $(VM_IMAGE)
	$(QEMU_IMG) convert -f raw -O qcow2 $(VM_IMAGE) $(VM_QCOW2_IMAGE)

run: run-iso $(RUN_DISK_IMAGE)
	QEMU="$(QEMU)" QEMU_FLAGS="$(QEMU_FLAGS)" QEMU_DISPLAY="$(QEMU_DISPLAY)" QEMU_KEYMAP="$(QEMU_KEYMAP)" QEMU_WINDOW_BOUNDS="$(QEMU_WINDOW_BOUNDS)" QEMU_WINDOW_TITLE="$(QEMU_WINDOW_TITLE)" ISO_IMAGE="$(RUN_ISO_IMAGE)" DISK_IMAGE="$(RUN_DISK_IMAGE)" scripts/run_qemu_display.sh

# Starts a disk that the installer wrote. Changes to it stay.
run-installed:
	QEMU="$(QEMU)" QEMU_FLAGS="$(QEMU_FLAGS)" QEMU_DISPLAY="$(QEMU_DISPLAY)" QEMU_KEYMAP="$(QEMU_KEYMAP)" QEMU_WINDOW_BOUNDS="$(QEMU_WINDOW_BOUNDS)" QEMU_WINDOW_TITLE="$(QEMU_WINDOW_TITLE)" ISO_IMAGE= DISK_IMAGE="$(INSTALLED_DISK)" scripts/run_qemu_display.sh

run-headless: run-iso $(RUN_DISK_IMAGE)
	ISO_IMAGE="$(RUN_ISO_IMAGE)" DISK_IMAGE="$(RUN_DISK_IMAGE)" scripts/run_qemu.sh --headless

run-ssh: run-iso $(RUN_DISK_IMAGE)
	ISO_IMAGE="$(RUN_ISO_IMAGE)" DISK_IMAGE="$(RUN_DISK_IMAGE)" scripts/run_qemu.sh --headless --ssh-forward=10022

smoke:
	scripts/smoke_test.sh

quick:
	scripts/quick_fixture.sh boot

quick-%:
	scripts/quick_fixture.sh $*

# The tests that run on this computer.
unit-tests:
	scripts/unit_tests.py

debug: iso
	scripts/debug_qemu.sh

test: smoke

clean:
	$(CARGO) clean
	$(CARGO) clean --manifest-path userland/Cargo.toml
	rm -rf build
	rm -f $(ISO_KERNEL)
	rm -f $(ISO_INITRD)
