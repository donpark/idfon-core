//! Where idfon keeps things.
//!
//! | what | default | with profile `p` |
//! | --- | --- | --- |
//! | home (config, models, records) | `$IDFON_HOME`, else `~/.idfon` | same |
//! | daemon data (identities, peers) | macOS: `~/Library/Application Support/Idfon/daemon`; else `<home>/daemon` | `…/Idfon/profiles/p`; `<home>/profiles/p` |
//! | daemon socket | `/tmp/idfon/idfond.sock` | `/tmp/idfon-p/idfond.sock` |
//! | config file | `<home>/config.toml` | same |
//!
//! With `IDFON_HOME` set, daemon data lives under it on every platform. The
//! macOS data dir is the one the Mac app has always used, so a daemon the
//! CLI starts and one the app starts open the same identity. The socket
//! stays short (unix socket paths are limited to ~104 bytes) and in `/tmp`,
//! where it is runtime state, never data.

use std::io;
use std::path::{Path, PathBuf};

/// Longest accepted profile name (longer names are truncated, as before).
pub const PROFILE_MAX_CHARS: usize = 64;

/// The idfon home: `IDFON_HOME`, else `~/.idfon`.
pub fn home() -> PathBuf {
    home_from(std::env::var_os("IDFON_HOME"), std::env::var_os("HOME"))
}

fn home_from(idfon_home: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    match idfon_home.filter(|value| !value.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(home.unwrap_or_default()).join(".idfon"),
    }
}

/// The active profile: `explicit`, else `IDFON_PROFILE`. `None` is the
/// default profile (also for `default`, empty, or invalid names).
pub fn profile(explicit: Option<&str>) -> Option<String> {
    let raw = match explicit.filter(|value| !value.is_empty()) {
        Some(value) => value.to_owned(),
        None => std::env::var("IDFON_PROFILE").ok()?,
    };
    valid_profile(&raw)
}

/// A usable profile name: ASCII letters, digits, `-`, `_`; at most
/// [`PROFILE_MAX_CHARS`] (longer input is truncated first); not `default`.
pub fn valid_profile(raw: &str) -> Option<String> {
    let name: String = raw.chars().take(PROFILE_MAX_CHARS).collect();
    let ok = !name.is_empty()
        && name != "default"
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    ok.then_some(name)
}

/// The daemon socket for a profile.
pub fn socket(profile: Option<&str>) -> PathBuf {
    runtime_dir(profile).join("idfond.sock")
}

/// The daemon's durable data dir for a profile.
pub fn data_dir(profile: Option<&str>) -> PathBuf {
    if std::env::var_os("IDFON_HOME").is_some_and(|value| !value.is_empty()) {
        return under(home(), "daemon", profile);
    }
    if cfg!(target_os = "macos") {
        let support =
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join("Library/Application Support/Idfon");
        return under(support, "daemon", profile);
    }
    under(home(), "daemon", profile)
}

fn under(base: PathBuf, default: &str, profile: Option<&str>) -> PathBuf {
    match profile {
        Some(name) => base.join("profiles").join(name),
        None => base.join(default),
    }
}

/// Where a profile's socket lives.
fn runtime_dir(profile: Option<&str>) -> PathBuf {
    match profile {
        Some(name) => PathBuf::from(format!("/tmp/idfon-{name}")),
        None => PathBuf::from("/tmp/idfon"),
    }
}

/// `<home>/config.toml`.
pub fn config_file() -> PathBuf {
    home().join("config.toml")
}

/// `<home>/models`.
pub fn models_dir() -> PathBuf {
    home().join("models")
}

/// Makes the directory a socket goes in, if it is missing, for this user
/// only. Anyone can make a directory in `/tmp`, so one there that another
/// user owns, or a link, is refused: its owner could put their own socket
/// where ours is expected and answer for the daemon. A directory whose parent
/// only its owner can write to is taken as it is.
#[cfg(unix)]
pub fn own_socket_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let shared_parent = dir
        .parent()
        .and_then(|parent| std::fs::metadata(parent).ok())
        .is_some_and(|parent| parent.mode() & 0o002 != 0);
    if !shared_parent {
        return Ok(());
    }
    let found = std::fs::symlink_metadata(dir)?;
    if !found.is_dir() || found.uid() != user_id() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} belongs to someone else; pass --socket with a path of your own",
                dir.display()
            ),
        ));
    }
    if found.mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Refuses a socket another user owns: a daemon's socket is its owner's
/// alone (0600), so theirs is not our daemon. A missing socket passes; the
/// connect that follows says so better.
#[cfg(unix)]
pub fn check_socket_owner(socket: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(socket) {
        Ok(found) if !may_be_ours(found.uid(), user_id()) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user, not to your daemon", socket.display()),
        )),
        _ => Ok(()),
    }
}

/// Root may use anyone's daemon; everyone else only their own.
#[cfg(unix)]
fn may_be_ours(owner: u32, user: u32) -> bool {
    owner == user || user == 0
}

#[cfg(unix)]
fn user_id() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Makes a data directory, if it is missing, and keeps everyone else out of
/// it: it holds the identity keys and every message. One we may not change
/// (`/tmp`, a mount) is used as it is.
pub fn private_data_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let found = std::fs::metadata(dir)?;
        if found.uid() == user_id() && found.mode() & 0o077 != 0 && found.mode() & 0o1000 == 0 {
            // A volume without permissions is no reason to refuse to start.
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_prefers_idfon_home() {
        assert_eq!(home_from(Some("/x".into()), Some("/h".into())), PathBuf::from("/x"));
        assert_eq!(
            home_from(Some("".into()), Some("/h".into())),
            PathBuf::from("/h/.idfon")
        );
        assert_eq!(home_from(None, Some("/h".into())), PathBuf::from("/h/.idfon"));
    }

    #[test]
    fn profiles_validate_like_before() {
        assert_eq!(valid_profile("alice").as_deref(), Some("alice"));
        assert_eq!(valid_profile("a-b_9").as_deref(), Some("a-b_9"));
        assert_eq!(valid_profile("default"), None);
        assert_eq!(valid_profile(""), None);
        assert_eq!(valid_profile("../evil"), None);
        assert_eq!(valid_profile("sp ace"), None);
        assert_eq!(valid_profile(&"a".repeat(80)).map(|p| p.len()), Some(64));
    }

    #[test]
    fn socket_paths_are_unchanged() {
        assert_eq!(socket(None), PathBuf::from("/tmp/idfon/idfond.sock"));
        assert_eq!(socket(Some("bob")), PathBuf::from("/tmp/idfon-bob/idfond.sock"));
    }

    #[cfg(unix)]
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("idfon-paths-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Security review 2026-11-26 M4: another user could make `/tmp/idfon`
    /// first and answer for the daemon.
    #[cfg(unix)]
    #[test]
    fn a_socket_dir_in_a_shared_place_is_ours_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let set = |path: &Path, mode| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        let shared = scratch("shared");
        set(&shared, 0o1777);

        let made = shared.join("made");
        own_socket_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700);
        set(&made, 0o755);
        own_socket_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700, "one an older build made is closed");

        let link = shared.join("link");
        std::os::unix::fs::symlink(&made, &link).unwrap();
        assert!(own_socket_dir(&link).is_err(), "a link in a shared place");

        // A directory of the user's own is theirs to share.
        let own = shared.join("made/own");
        std::fs::create_dir(&own).unwrap();
        set(&own, 0o755);
        own_socket_dir(&own).unwrap();
        assert_eq!(mode(&own), 0o755);
        std::fs::remove_dir_all(&shared).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_another_user_owns_is_not_ours() {
        assert!(may_be_ours(501, 501));
        assert!(may_be_ours(501, 0), "root may use anyone's daemon");
        assert!(!may_be_ours(502, 501));
        assert!(!may_be_ours(0, 501), "nor is root's ours");
        assert!(check_socket_owner(Path::new("/nonexistent/idfond.sock")).is_ok());
        if user_id() != 0 {
            assert!(check_socket_owner(Path::new("/dev/null")).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_data_dir_keeps_everyone_else_out() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let base = scratch("data");
        let dir = base.join("profiles/work");
        private_data_dir(&dir).unwrap();
        assert_eq!((mode(&dir), mode(&base.join("profiles"))), (0o700, 0o700));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        private_data_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700, "one an older build made is closed");
        std::fs::remove_dir_all(&base).unwrap();
    }
}
