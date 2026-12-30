//! Shared secret helpers and tracking of Twitch login tabs so nothing they visit is recorded in
//! history or the browser session.

use std::cell::RefCell;
use std::fmt;
use std::time::Duration;

/// How long a login flow is allowed to wait before timing out.
pub const STATE_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// Overwrites `bytes` with zeros in a way the compiler may not remove.
pub fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: `byte` is a valid, exclusive reference.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
}

pub fn wipe_string(text: &mut String) {
    // SAFETY: zeros are valid UTF-8.
    wipe(unsafe { text.as_bytes_mut() });
    text.clear();
}

/// A token. Its memory is zeroed when dropped and it never prints itself.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe_string(&mut self.0);
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Tabs opened for logging in, until they are closed. Nothing they visit is recorded.
#[derive(Default)]
pub struct Guard {
    tabs: Vec<i32>,
}

impl Guard {
    pub fn bind(&mut self, tab_id: i32) {
        if !self.tabs.contains(&tab_id) {
            self.tabs.push(tab_id);
        }
    }

    pub fn is_login_tab(&self, tab_id: i32) -> bool {
        self.tabs.contains(&tab_id)
    }

    /// The tab is gone. Whether it was a login tab.
    pub fn forget(&mut self, tab_id: i32) -> bool {
        let was = self.is_login_tab(tab_id);
        self.tabs.retain(|&t| t != tab_id);
        was
    }
}

thread_local! {
    /// Used on the UI thread only, where WebView2 raises its events.
    static GUARD: RefCell<Guard> = RefCell::default();
}

pub fn with_guard<R>(f: impl FnOnce(&mut Guard) -> R) -> R {
    GUARD.with(|g| f(&mut g.borrow_mut()))
}

/// Whether `tab_id` was opened for logging in: nothing in it goes into history or the session.
pub fn is_login_tab(tab_id: i32) -> bool {
    with_guard(|g| g.is_login_tab(tab_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_tracks_login_tabs_without_duplicates() {
        let mut guard = Guard::default();
        assert!(!guard.is_login_tab(7));
        guard.bind(7);
        guard.bind(7);
        assert!(guard.is_login_tab(7));
        assert!(!guard.is_login_tab(8));
        assert!(guard.forget(7));
        assert!(!guard.is_login_tab(7));
        assert!(!guard.forget(7));
    }

    #[test]
    fn secrets_do_not_print() {
        let secret = Secret::new("topsecret".into());
        assert_eq!(format!("{secret:?}"), "<redacted>");
        let mut s = String::from("abc");
        wipe_string(&mut s);
        assert!(s.is_empty());
    }
}
