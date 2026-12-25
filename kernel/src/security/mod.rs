//! Users and their rights.

pub mod sandbox;

use sandbox::SandboxId;

pub type UserId = u32;
pub type GroupId = u32;

pub const ROOT_UID: UserId = 0;
pub const ROOT_GID: GroupId = 0;
/// Whoever may play and record sound, as on Debian.
pub const AUDIO_GID: GroupId = 29;

pub const MAX_GROUPS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Credentials {
    pub uid: UserId,
    pub gid: GroupId,
    pub euid: UserId,
    pub egid: GroupId,
    pub suid: UserId,
    pub sgid: GroupId,
    pub groups: [GroupId; MAX_GROUPS],
    pub group_count: usize,
    /// The innermost sandbox in which the program is. It can be gone.
    pub sandbox: Option<SandboxId>,
    /// Setuid programs that it starts do not get the rights of their owner.
    pub keeps_rights: bool,
}

/// `CAP_CHECKPOINT_RESTORE` is the last one.
pub const LAST_CAPABILITY: u64 = 40;
pub const ALL_CAPABILITIES: u64 = (1 << (LAST_CAPABILITY + 1)) - 1;

pub const SETUID: u16 = 0o4000;
/// On a directory: new files belong to the directory's group.
pub const SETGID: u16 = 0o2000;
/// On a directory: only the owner of a file may remove or rename it.
pub const STICKY: u16 = 0o1000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileMode(pub u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileMetadata {
    pub owner: UserId,
    pub group: GroupId,
    pub mode: FileMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

impl Credentials {
    pub const fn root() -> Self {
        Self {
            uid: ROOT_UID,
            gid: ROOT_GID,
            euid: ROOT_UID,
            egid: ROOT_GID,
            suid: ROOT_UID,
            sgid: ROOT_GID,
            groups: [ROOT_GID; MAX_GROUPS],
            group_count: 1,
            sandbox: None,
            keeps_rights: false,
        }
    }

    pub const fn user(uid: UserId, gid: GroupId) -> Self {
        Self {
            uid,
            gid,
            euid: uid,
            egid: gid,
            suid: uid,
            sgid: gid,
            groups: [gid; MAX_GROUPS],
            group_count: 1,
            sandbox: None,
            keeps_rights: false,
        }
    }

    pub const fn is_superuser(&self) -> bool {
        self.euid == ROOT_UID
    }

    /// The rights of root in the numbers of Linux. Others have none of them.
    pub const fn capabilities(&self) -> u64 {
        if self.is_superuser() {
            ALL_CAPABILITIES
        } else {
            0
        }
    }

    /// Whether the program may change the system itself, and not only files. In a sandbox
    /// nobody may.
    pub const fn may_administer(&self) -> bool {
        self.is_superuser() && self.sandbox.is_none()
    }

    /// The user who started the program, without the rights that a setuid file
    /// adds.
    pub fn real(mut self) -> Self {
        self.euid = self.uid;
        self.egid = self.gid;
        self
    }

    /// Files from a sandbox must not give their rights to those outside who run them.
    fn mode_for_files(&self, mode: u16, is_dir: bool) -> u16 {
        if self.sandbox.is_some() && !is_dir {
            mode & !(SETUID | SETGID)
        } else {
            mode
        }
    }

    pub fn in_group(&self, group: GroupId) -> bool {
        if self.egid == group {
            return true;
        }
        self.groups[..self.group_count.min(self.groups.len())]
            .iter()
            .any(|candidate| *candidate == group)
    }
}

impl FileMode {
    pub const fn new(bits: u16) -> Self {
        Self(bits)
    }

    fn bit(self, access: Access, shift: u16) -> bool {
        let bit = match access {
            Access::Read => 0o4,
            Access::Write => 0o2,
            Access::Execute => 0o1,
        };
        self.0 & (bit << shift) != 0
    }
}

impl FileMetadata {
    pub const fn new(owner: UserId, group: GroupId, mode: u16) -> Self {
        Self {
            owner,
            group,
            mode: FileMode::new(mode),
        }
    }

    pub fn can_access(&self, creds: Credentials, access: Access) -> bool {
        if creds.is_superuser() {
            return true;
        }

        if creds.euid == self.owner {
            return self.mode.bit(access, 6);
        }

        if creds.in_group(self.group) {
            return self.mode.bit(access, 3);
        }

        self.mode.bit(access, 0)
    }

    /// Whether names may be added to and removed from this directory.
    pub fn can_change_directory(&self, creds: Credentials) -> bool {
        self.can_access(creds, Access::Write) && self.can_access(creds, Access::Execute)
    }

    /// Whether a file in this directory may be removed or renamed.
    pub fn can_remove(&self, file: &FileMetadata, creds: Credentials) -> bool {
        self.can_change_directory(creds)
            && (self.mode.0 & STICKY == 0
                || creds.is_superuser()
                || creds.euid == file.owner
                || creds.euid == self.owner)
    }

    /// Group and mode of something new in this directory.
    pub fn for_new(&self, creds: Credentials, mode: u16, is_dir: bool) -> (GroupId, u16) {
        let mode = creds.mode_for_files(mode, is_dir);
        if self.mode.0 & SETGID == 0 {
            (creds.egid, mode)
        } else if is_dir {
            (self.group, mode | SETGID)
        } else {
            (self.group, mode)
        }
    }

    /// The mode that `chmod` sets, or nothing if it is not allowed.
    pub fn after_chmod(&self, creds: Credentials, mode: u16, is_dir: bool) -> Option<u16> {
        let mode = creds.mode_for_files(mode, is_dir);
        if creds.is_superuser() {
            Some(mode)
        } else if creds.euid != self.owner {
            None
        } else if creds.in_group(self.group) {
            Some(mode)
        } else {
            Some(mode & !SETGID)
        }
    }

    /// Whether `chown` is allowed: the owner may only pass the file to another of
    /// their own groups.
    pub fn can_chown(&self, creds: Credentials, uid: UserId, gid: GroupId) -> bool {
        creds.is_superuser()
            || (creds.euid == self.owner
                && (uid == u32::MAX || uid == self.owner)
                && (gid == u32::MAX || gid == self.group || creds.in_group(gid)))
    }

    /// The mode after a change of owner or contents: the file no longer runs with
    /// the rights of its owner.
    pub fn without_privileges(&self) -> u16 {
        let mode = self.mode.0;
        if mode & 0o010 != 0 {
            mode & !(SETUID | SETGID)
        } else {
            mode & !SETUID
        }
    }
}

pub fn init() {
    self_test();
    sandbox::self_test();
}

pub fn self_test() {
    let private = FileMetadata::new(ROOT_UID, ROOT_GID, 0o600);
    let executable = FileMetadata::new(1000, 1000, 0o755);
    let user = Credentials::user(1000, 1000);

    if private.can_access(user, Access::Read) {
        panic!("permission self-test allowed user to read root private file");
    }
    if !private.can_access(Credentials::root(), Access::Write) {
        panic!("permission self-test denied root write");
    }
    if !executable.can_access(user, Access::Execute) {
        panic!("permission self-test denied executable bit");
    }

    let other = Credentials::user(1001, 1001);
    let shared = FileMetadata::new(ROOT_UID, 50, 0o3777);
    let program = FileMetadata::new(1000, 1000, 0o6755);
    assert!(
        shared.can_remove(&executable, user)
            && !shared.can_remove(&executable, other)
            && shared.for_new(user, 0o644, false) == (50, 0o644)
            && shared.for_new(user, 0o755, true) == (50, 0o2755)
            && executable.after_chmod(other, 0o777, false).is_none()
            && executable.after_chmod(user, 0o4755, false) == Some(0o4755)
            && !executable.can_chown(user, 1001, u32::MAX)
            && !executable.can_chown(user, u32::MAX, 1001)
            && executable.can_chown(user, 1000, 1000)
            && program.without_privileges() == 0o755,
        "permission self-test failed for shared directories or ownership"
    );

    crate::println!("Permissions self-test passed.");
}
