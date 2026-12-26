//! The last successful provider belongs to the selected account.
use std::fs;
use std::path::Path;

const FILE: &str = "anisette-server";

pub(super) fn read(dir: &Path) -> Option<String> {
    let value = fs::read_to_string(dir.join(FILE)).ok()?;
    let server = value.trim().trim_end_matches('/');
    (!server.is_empty() && !server.contains(char::is_whitespace)).then(|| server.to_owned())
}

pub(super) fn remember(dir: &Path, server: &str) -> std::io::Result<()> {
    if read(dir).as_deref() == Some(server) {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let temp = dir.join("anisette-server.tmp");
    fs::write(&temp, server)?;
    fs::rename(temp, dir.join(FILE))
}

pub(super) fn forget(dir: &Path) {
    let _ = fs::remove_file(dir.join(FILE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_and_forget_are_scoped_to_one_account() {
        let home = std::env::temp_dir().join(format!("siboot-history-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let a = home.join("a");
        let b = home.join("b");
        remember(&a, "previous/").unwrap();
        assert_eq!(read(&a).as_deref(), Some("previous"));
        assert_eq!(read(&b), None);
        remember(&b, "second").unwrap();
        remember(&a, "first").unwrap();
        assert_eq!(read(&a).as_deref(), Some("first"));
        assert_eq!(read(&b).as_deref(), Some("second"));
        forget(&b);
        assert_eq!(read(&b), None);
        assert_eq!(read(&a).as_deref(), Some("first"));
        forget(&a);
        fs::remove_dir(a).unwrap();
        fs::remove_dir(b).unwrap();
        fs::remove_dir(home).unwrap();
    }

    #[test]
    fn forgetting_the_last_account_never_transfers_a_global_preference() {
        use super::super::{apple_session, login_servers, saved, Saved, SERVERS};

        let home = std::env::temp_dir().join(format!("siboot-legacy-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let storage = home.join("isideload");
        let first = "one@example.invalid";
        let second = "two@example.invalid";
        saved::remember(&home, second).unwrap();
        saved::remember(&home, first).unwrap();
        remember(&home, "unattributed").unwrap();
        let dir = apple_session::account_dir(&storage, first);
        remember(&dir, "selected").unwrap();
        let (order, prefer) = login_servers(&storage, first, None, &Saved::RunOut);
        assert_eq!(order[0], "selected");
        assert!(prefer);
        let (order, _) = login_servers(&storage, first, Some("forced"), &Saved::RunOut);
        assert_eq!(order, ["forced"]);
        saved::forget(&home, first).unwrap();
        forget(&dir);
        assert_eq!(saved::list(&home), [second]);
        let (order, prefer) = login_servers(&storage, second, None, &Saved::RunOut);
        assert_eq!(order[0], SERVERS[0]);
        assert!(prefer);
        assert!(!login_servers(&storage, first, None, &Saved::None).1);
        assert_eq!(read(&home).as_deref(), Some("unattributed"));
        forget(&home);
        fs::remove_file(saved::path(&home)).unwrap();
        fs::remove_dir(dir).unwrap();
        fs::remove_dir(storage).unwrap();
        fs::remove_dir(home).unwrap();
    }
}