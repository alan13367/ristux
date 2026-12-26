//! User, groups, and limits of the current process.

use super::{Pid, Process, current_pid, with_current, with_current_read, with_table};
use crate::security::Credentials;

pub fn current_uid() -> u32 {
    with_current_read(|p| p.credentials.uid).unwrap_or(0)
}

pub fn current_euid() -> u32 {
    with_current_read(|p| p.credentials.euid).unwrap_or(0)
}

pub fn current_gid() -> u32 {
    with_current_read(|p| p.credentials.gid).unwrap_or(0)
}

pub fn current_egid() -> u32 {
    with_current_read(|p| p.credentials.egid).unwrap_or(0)
}

pub fn current_resuid() -> Option<(u32, u32, u32)> {
    with_current_read(|p| (p.credentials.uid, p.credentials.euid, p.credentials.suid))
}

pub fn current_resgid() -> Option<(u32, u32, u32)> {
    with_current_read(|p| (p.credentials.gid, p.credentials.egid, p.credentials.sgid))
}

/// From now on, setuid programs do not get the rights of their owner. This cannot be undone.
pub fn keep_rights() {
    let _ = with_current(|process| process.credentials.keeps_rights = true);
}

pub fn set_current_uid(uid: u32) -> Result<(), ()> {
    change_ids(|p| {
        if p.credentials.is_superuser() {
            p.credentials.uid = uid;
            p.credentials.euid = uid;
            p.credentials.suid = uid;
            return Ok(());
        }
        if uid == p.credentials.uid || uid == p.credentials.suid {
            p.credentials.euid = uid;
            return Ok(());
        }
        Err(())
    })
}

pub fn set_current_gid(gid: u32) -> Result<(), ()> {
    change_ids(|p| {
        if p.credentials.is_superuser() {
            p.credentials.gid = gid;
            p.credentials.egid = gid;
            p.credentials.sgid = gid;
            return Ok(());
        }
        if gid == p.credentials.gid || gid == p.credentials.sgid {
            p.credentials.egid = gid;
            return Ok(());
        }
        Err(())
    })
}

pub fn set_current_resuid(
    ruid: Option<u32>,
    euid: Option<u32>,
    suid: Option<u32>,
) -> Result<(), ()> {
    change_ids(|p| {
        let old = p.credentials;
        let allowed =
            |uid: u32| old.is_superuser() || uid == old.uid || uid == old.euid || uid == old.suid;
        if let Some(uid) = ruid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = euid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = suid {
            if !allowed(uid) {
                return Err(());
            }
        }
        if let Some(uid) = ruid {
            p.credentials.uid = uid;
        }
        if let Some(uid) = euid {
            p.credentials.euid = uid;
        }
        if let Some(uid) = suid {
            p.credentials.suid = uid;
        }
        Ok(())
    })
}

/// Changes who the current process is. What it knows from before, others with its new user may
/// not see.
fn change_ids(f: impl FnOnce(&mut Process) -> Result<(), ()>) -> Result<(), ()> {
    with_current(|process| {
        let ids = |process: &Process| {
            let it = &process.credentials;
            (it.uid, it.euid, it.gid, it.egid)
        };
        let old = ids(process);
        let result = f(process);
        process.is_private |= old != ids(process);
        result
    })
    .unwrap_or(Err(()))
}

/// As the old calls `setreuid` and `setregid` choose the saved id: it follows the
/// effective one if the program sets the real one, or an effective one that is not real.
fn set_real_and_effective(
    ids: (&mut u32, &mut u32, &mut u32),
    real: Option<u32>,
    effective: Option<u32>,
    is_superuser: bool,
) -> Result<(), ()> {
    let (old_real, old_effective, old_saved) = (*ids.0, *ids.1, *ids.2);
    let may_be_real = |id| is_superuser || id == old_real || id == old_effective;
    let may_be_effective = |id| may_be_real(id) || id == old_saved;
    if !real.is_none_or(may_be_real) || !effective.is_none_or(may_be_effective) {
        return Err(());
    }
    *ids.0 = real.unwrap_or(old_real);
    *ids.1 = effective.unwrap_or(old_effective);
    if real.is_some() || effective.is_some_and(|id| id != old_real) {
        *ids.2 = *ids.1;
    }
    Ok(())
}

pub fn set_current_reuid(real: Option<u32>, effective: Option<u32>) -> Result<(), ()> {
    change_ids(|process| {
        let ids = &mut process.credentials;
        let is_superuser = ids.is_superuser();
        let all = (&mut ids.uid, &mut ids.euid, &mut ids.suid);
        set_real_and_effective(all, real, effective, is_superuser)
    })
}

pub fn set_current_regid(real: Option<u32>, effective: Option<u32>) -> Result<(), ()> {
    change_ids(|process| {
        let ids = &mut process.credentials;
        let is_superuser = ids.is_superuser();
        let all = (&mut ids.gid, &mut ids.egid, &mut ids.sgid);
        set_real_and_effective(all, real, effective, is_superuser)
    })
}

/// Process group and session of a process, or of the current one.
pub fn credentials_of(pid: Pid) -> Option<Credentials> {
    with_table(|table| Some(table.get_visible(pid)?.credentials))
}

pub fn group_and_session(pid: Pid) -> Option<(Pid, Pid)> {
    let pid = if pid == 0 { current_pid()? } else { pid };
    with_table(|table| {
        let process = table.get_visible(pid)?;
        Some((process.pgrp, process.sid))
    })
}

pub fn set_current_resgid(
    rgid: Option<u32>,
    egid: Option<u32>,
    sgid: Option<u32>,
) -> Result<(), ()> {
    change_ids(|p| {
        let old = p.credentials;
        let allowed =
            |gid: u32| old.is_superuser() || gid == old.gid || gid == old.egid || gid == old.sgid;
        if let Some(gid) = rgid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = egid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = sgid {
            if !allowed(gid) {
                return Err(());
            }
        }
        if let Some(gid) = rgid {
            p.credentials.gid = gid;
        }
        if let Some(gid) = egid {
            p.credentials.egid = gid;
        }
        if let Some(gid) = sgid {
            p.credentials.sgid = gid;
        }
        Ok(())
    })
}

pub fn set_current_groups(groups: &[u32]) -> Result<(), ()> {
    with_current(|p| {
        if !p.credentials.is_superuser() || groups.len() > p.credentials.groups.len() {
            return Err(());
        }
        p.credentials.groups = [0; crate::security::MAX_GROUPS];
        for (index, group) in groups.iter().copied().enumerate() {
            p.credentials.groups[index] = group;
        }
        p.credentials.group_count = groups.len();
        Ok(())
    })
    .unwrap_or(Err(()))
}

pub fn current_groups_snapshot() -> Option<([u32; crate::security::MAX_GROUPS], usize)> {
    with_current_read(|p| {
        (
            p.credentials.groups,
            p.credentials.group_count.min(p.credentials.groups.len()),
        )
    })
}

pub fn set_current_umask(mask: u16) -> u16 {
    with_current(|p| {
        let old = p.umask;
        p.umask = mask & 0o777;
        old
    })
    .unwrap_or(0o022)
}
