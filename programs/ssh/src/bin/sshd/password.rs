//! The passwords in `/etc/shadow`.

#[allow(dead_code)]
#[path = "../../../../../userland/src/password.rs"]
mod hashes;

/// Whether this is the password of the account. It takes the same time when there is none.
pub fn is_right(user: Option<&str>, password: &str) -> bool {
    let shadow = crate::read("/etc/shadow").unwrap_or_default();
    let stored = user.and_then(|user| {
        let mut lines = shadow.lines().map(|line| line.split(':'));
        lines.find_map(|mut fields| (fields.next()? == user).then(|| fields.next())?)
    });
    // An empty password opens nothing from the network, and `!` before one means it is locked.
    match stored.filter(|stored| stored.starts_with('$')) {
        Some(stored) => hashes::verify(stored.as_bytes(), password.as_bytes()),
        None => {
            hashes::hash(password.as_bytes(), &[0; 16]);
            false
        }
    }
}
