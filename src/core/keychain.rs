pub use tty7_core::core::keychain::{
    CredentialKind, CredentialRef, SERVICE_KEY_PASSPHRASE, SERVICE_PASSWORD, endpoint_account,
    key_account_from_contents,
};
use tty7_core::core::ssh_profile::login_user;

#[derive(Debug)]
pub enum CredentialError {
    Backend(String),
}

impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialError::Backend(reason) => write!(f, "credential store error: {reason}"),
        }
    }
}

impl std::error::Error for CredentialError {}

pub type CredentialResult<T> = Result<T, CredentialError>;

/// The accounts a login's password can be filed under: the one named after the
/// user it logs in as, then the one it had when the host's blank user was
/// written down as it stood.
fn password_accounts(user: &str, host: &str, port: u16) -> (String, Option<String>) {
    let login = login_user(user);
    let account = endpoint_account(&login, host, port);
    let unnamed = endpoint_account("", host, port);
    let had_no_name = login == login_user("") && unnamed != account;
    (account, had_no_name.then_some(unnamed))
}

/// Passwords are filed by the user they log in as, so a host whose user is
/// blank and one that spells the same name out have one password between them.
pub trait CredentialStore: Send + Sync {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>>;

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()>;

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()>;

    fn password_for(&self, user: &str, host: &str, port: u16) -> CredentialResult<Option<String>> {
        let (account, unnamed) = password_accounts(user, host, port);
        match (self.get(SERVICE_PASSWORD, &account)?, unnamed) {
            (None, Some(unnamed)) => self.get(SERVICE_PASSWORD, &unnamed),
            (found, _) => Ok(found),
        }
    }

    fn set_password(
        &self,
        user: &str,
        host: &str,
        port: u16,
        secret: &str,
    ) -> CredentialResult<CredentialRef> {
        let (account, unnamed) = password_accounts(user, host, port);
        self.set(SERVICE_PASSWORD, &account, secret)?;
        // Not a failure of the save: the new one is found first, and
        // forgetting it goes after both.
        if let Some(unnamed) = unnamed
            && let Err(e) = self.delete(SERVICE_PASSWORD, &unnamed)
        {
            log::warn!("could not remove the password an earlier version saved: {e}");
        }
        Ok(CredentialRef {
            kind: CredentialKind::Password,
            account,
        })
    }

    fn delete_password(&self, user: &str, host: &str, port: u16) -> CredentialResult<()> {
        let (account, unnamed) = password_accounts(user, host, port);
        let named = self.delete(SERVICE_PASSWORD, &account);
        match unnamed {
            Some(unnamed) => named.and(self.delete(SERVICE_PASSWORD, &unnamed)),
            None => named,
        }
    }

    /// Whether there is nothing in it, and there is no use in looking for what
    /// to ask it for: the account of a key's passphrase takes reading the key.
    fn is_none(&self) -> bool {
        false
    }

    fn passphrase_for_key(&self, key_sha512_hex: &str) -> CredentialResult<Option<String>> {
        self.get(SERVICE_KEY_PASSPHRASE, key_sha512_hex)
    }

    fn set_key_passphrase(
        &self,
        key_sha512_hex: &str,
        secret: &str,
    ) -> CredentialResult<CredentialRef> {
        self.set(SERVICE_KEY_PASSPHRASE, key_sha512_hex, secret)?;
        Ok(CredentialRef::key_passphrase(key_sha512_hex.to_string()))
    }

    fn delete_key_passphrase(&self, key_sha512_hex: &str) -> CredentialResult<()> {
        self.delete(SERVICE_KEY_PASSPHRASE, key_sha512_hex)
    }
}

/// The system's keychain. In a test it is one that is empty when the test
/// starts and gone when it ends: what the machine a test runs on has saved is
/// none of the test's, to read or to change.
#[derive(Debug, Default, Clone, Copy)]
pub struct OsCredentialStore;

#[cfg(test)]
thread_local! {
    /// How many secrets a test's own thread has asked the system for.
    pub(crate) static ASKED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Set, the system refuses a test's own thread to delete any.
    pub(crate) static NO_DELETING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static KEYCHAIN: InMemoryCredentialStore = InMemoryCredentialStore::new();
}

#[cfg(test)]
impl CredentialStore for OsCredentialStore {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
        ASKED.set(ASKED.get() + 1);
        KEYCHAIN.with(|keychain| keychain.get(service, account))
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
        KEYCHAIN.with(|keychain| keychain.set(service, account, secret))
    }

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
        if NO_DELETING.get() {
            return Err(CredentialError::Backend("locked".into()));
        }
        KEYCHAIN.with(|keychain| keychain.delete(service, account))
    }
}

#[cfg(not(test))]
impl CredentialStore for OsCredentialStore {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(CredentialError::Backend(e.to_string())),
        }
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        entry
            .set_password(secret)
            .map_err(|e| CredentialError::Backend(e.to_string()))
    }

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
        let entry = keyring::Entry::new(service, account)
            .map_err(|e| CredentialError::Backend(e.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(CredentialError::Backend(e.to_string())),
        }
    }
}

/// A store with nothing in it, for building a spec whose secrets are going to
/// be stripped anyway. Asking the real one costs a trip to `securityd` per
/// credential, and the callers that want no secrets are the ones on the UI
/// thread.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCredentials;

impl CredentialStore for NoCredentials {
    fn is_none(&self) -> bool {
        true
    }

    fn get(&self, _service: &str, _account: &str) -> CredentialResult<Option<String>> {
        Ok(None)
    }

    fn set(&self, _service: &str, _account: &str, _secret: &str) -> CredentialResult<()> {
        Err(CredentialError::Backend(
            "this store holds no credentials".into(),
        ))
    }

    fn delete(&self, _service: &str, _account: &str) -> CredentialResult<()> {
        Ok(())
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub struct InMemoryCredentialStore {
    entries: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
}

#[cfg(test)]
impl InMemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .expect("credential store poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
impl CredentialStore for InMemoryCredentialStore {
    fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
        let entries = self.entries.lock().expect("credential store poisoned");
        Ok(entries
            .get(&(service.to_string(), account.to_string()))
            .cloned())
    }

    fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
        let mut entries = self.entries.lock().expect("credential store poisoned");
        entries.insert(
            (service.to_string(), account.to_string()),
            secret.to_string(),
        );
        Ok(())
    }

    fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
        let mut entries = self.entries.lock().expect("credential store poisoned");
        entries.remove(&(service.to_string(), account.to_string()));
        Ok(())
    }
}

/// A login that is not a blank user's, whoever runs the tests.
#[cfg(test)]
pub(crate) fn another_user() -> String {
    format!("not-{}", login_user(""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_memory_store_get_set_delete() {
        let store = InMemoryCredentialStore::new();
        assert!(store.is_empty());

        assert_eq!(store.password_for("deploy", "host", 22).unwrap(), None);

        let cref = store.set_password("deploy", "host", 22, "hunter2").unwrap();
        assert_eq!(cref, CredentialRef::password("deploy", "host", 22));
        assert_eq!(
            store.password_for("deploy", "host", 22).unwrap().as_deref(),
            Some("hunter2")
        );

        store.set_password("deploy", "host", 22, "newpass").unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(
            store.password_for("deploy", "host", 22).unwrap().as_deref(),
            Some("newpass")
        );

        store.delete_password("deploy", "host", 22).unwrap();
        assert_eq!(store.password_for("deploy", "host", 22).unwrap(), None);
        store.delete_password("deploy", "host", 22).unwrap();
        assert!(store.is_empty());
    }

    /// The name a blank user logs in as, which the tests below are about.
    fn me() -> String {
        let me = login_user("");
        assert!(!me.is_empty(), "the environment names this machine's user");
        me
    }

    /// A blank user logs in under this machine's name, so its password is that
    /// login's however the user is written, and nobody else's.
    #[test]
    fn a_blank_user_and_the_name_it_logs_in_as_share_a_password() {
        let me = me();
        for (saver, reader) in [("", me.as_str()), (me.as_str(), "")] {
            let store = InMemoryCredentialStore::new();
            store.set_password(saver, "host", 22, "pw").unwrap();
            let read = store.password_for(reader, "host", 22).unwrap();
            assert_eq!(read.as_deref(), Some("pw"), "{saver:?} to {reader:?}");
            let other = store.password_for(&another_user(), "host", 22);
            assert_eq!(other.unwrap(), None);
            store.delete_password(reader, "host", 22).unwrap();
            assert!(store.is_empty(), "{saver:?} to {reader:?}");
        }
    }

    /// What earlier versions saved for a host with no user: it still logs in,
    /// and does not outlive the password that replaces it or being forgotten.
    #[test]
    fn a_password_saved_under_no_user_is_found_and_let_go_of() {
        let (me, other) = (me(), another_user());
        let before = || {
            let store = InMemoryCredentialStore::new();
            store.set(SERVICE_PASSWORD, "@host:22", "old").unwrap();
            store.set(SERVICE_PASSWORD, "@host:23", "other").unwrap();
            store
        };
        let read = |store: &InMemoryCredentialStore, user: &str, port| {
            store.password_for(user, "host", port).unwrap()
        };
        for user in ["", me.as_str()] {
            let store = before();
            assert_eq!(read(&store, user, 22).as_deref(), Some("old"));
            assert_eq!(read(&store, &other, 22), None, "not {other}'s password");

            store.set_password(user, "host", 22, "new").unwrap();
            assert_eq!(read(&store, user, 22).as_deref(), Some("new"));
            assert_eq!(store.len(), 2, "the old one is not left behind");

            let store = before();
            store.delete_password(user, "host", 22).unwrap();
            assert_eq!(read(&store, user, 22), None);
            assert_eq!(read(&store, user, 23).as_deref(), Some("other"));

            let store = before();
            store.set_password(&other, "host", 22, "hers").unwrap();
            store.delete_password(&other, "host", 22).unwrap();
            assert_eq!(read(&store, user, 22).as_deref(), Some("old"));
        }
    }

    /// One account the keychain refuses to delete is reported, and does not
    /// keep the other one from being deleted.
    #[test]
    fn forgetting_a_password_tries_both_of_its_accounts() {
        struct Stuck(InMemoryCredentialStore, String);
        impl CredentialStore for Stuck {
            fn get(&self, service: &str, account: &str) -> CredentialResult<Option<String>> {
                self.0.get(service, account)
            }
            fn set(&self, service: &str, account: &str, secret: &str) -> CredentialResult<()> {
                self.0.set(service, account, secret)
            }
            fn delete(&self, service: &str, account: &str) -> CredentialResult<()> {
                if account == self.1 {
                    return Err(CredentialError::Backend("locked".into()));
                }
                self.0.delete(service, account)
            }
        }
        let own = endpoint_account(&me(), "host", 22);
        let accounts = [own.as_str(), "@host:22"];
        for stuck in accounts {
            let store = Stuck(InMemoryCredentialStore::new(), stuck.to_string());
            for account in accounts {
                store.set(SERVICE_PASSWORD, account, "pw").unwrap();
            }
            assert!(store.delete_password("", "host", 22).is_err(), "{stuck}");
            assert_eq!(store.0.len(), 1, "{stuck}");
        }
    }

    #[test]
    fn key_passphrase_helpers_use_the_key_service() {
        let store = InMemoryCredentialStore::new();
        let key_id = key_account_from_contents(b"encrypted-key-bytes");
        assert_eq!(store.passphrase_for_key(&key_id).unwrap(), None);

        let cref = store.set_key_passphrase(&key_id, "s3cret").unwrap();
        assert_eq!(cref.kind, CredentialKind::KeyPassphrase);
        assert_eq!(cref.service(), "tty7-ssh-key");
        assert_eq!(
            store.passphrase_for_key(&key_id).unwrap().as_deref(),
            Some("s3cret")
        );

        store.set_password("deploy", "host", 22, "pw").unwrap();
        assert_eq!(store.len(), 2);

        store.delete_key_passphrase(&key_id).unwrap();
        assert_eq!(store.passphrase_for_key(&key_id).unwrap(), None);
    }
}
