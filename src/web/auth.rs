//! The page's password: one for everyone, or none.
//!
//! Logging in hands the browser a random cookie, remembered here until the
//! process ends, the password changes or it logs out. Guessing is held to about
//! one try a second for each address, which is plenty for a person and useless
//! for a program, and keeps nobody else out.

use std::collections::{HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

const COOKIE: &str = "neewer_bridge";
/// Browsers logged in at once; the longest logged in goes first.
const MAX_LOGINS: usize = 64;
/// Wrong guesses that can be paid for at once.
const MAX_GUESSING: usize = 32;
/// What a wrong guess costs whoever made it.
const WRONG_COSTS: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Inner {
    password: String,
    logins: VecDeque<String>,
}

#[derive(Default)]
pub struct Auth {
    inner: Mutex<Inner>,
    /// Where a guess is being judged and paid for.
    guessing: Mutex<HashSet<IpAddr>>,
}


#[derive(Debug, PartialEq, Eq)]
pub enum Login {
    /// Come in; the `Set-Cookie` value, if one is needed.
    Welcome(Option<String>),
    Wrong,
    /// Their last wrong guess is still being paid for.
    TooFast,
}

impl Auth {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Set the password (empty = none). A different one logs everybody out.
    pub fn set_password(&self, password: &str) {
        let mut inner = self.lock();
        if inner.password != password {
            inner.password = password.to_string();
            inner.logins.clear();
        }
    }

    pub fn required(&self) -> bool {
        !self.lock().password.is_empty()
    }

    /// Whether a request with this `Cookie` header may go ahead.
    pub fn allows(&self, cookies: &str) -> bool {
        let inner = self.lock();
        inner.password.is_empty()
            || token(cookies).is_some_and(|t| inner.logins.iter().any(|known| same(known.as_bytes(), t.as_bytes())))
    }

    pub async fn log_in(&self, password: &str, from: IpAddr) -> Login {
        let from = from.to_canonical();
        let guessing = || self.guessing.lock().unwrap_or_else(|p| p.into_inner());
        {
            // One machine can have as many IPv6 addresses as it likes, so there
            // is a limit to all of them together too.
            let mut guessing = guessing();
            if guessing.len() >= MAX_GUESSING || !guessing.insert(from) {
                return Login::TooFast;
            }
        }
        let (open, right) = {
            let inner = self.lock();
            (inner.password.is_empty(), same(inner.password.as_bytes(), password.as_bytes()))
        };
        if !right && !open {
            tokio::time::sleep(WRONG_COSTS).await;
        }
        guessing().remove(&from);
        if open {
            return Login::Welcome(None);
        }
        if !right {
            return Login::Wrong;
        }
        let mut raw = [0u8; 32];
        if getrandom::fill(&mut raw).is_err() {
            // No randomness, no safe cookie.
            return Login::TooFast;
        }
        let token: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let mut inner = self.lock();
        inner.logins.push_back(token.clone());
        while inner.logins.len() > MAX_LOGINS {
            inner.logins.pop_front();
        }
        Login::Welcome(Some(format!("{COOKIE}={token}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Strict")))
    }

    pub fn log_out(&self, cookies: &str) {
        if let Some(t) = token(cookies) {
            self.lock().logins.retain(|known| known != t);
        }
    }
}

/// This page's cookie out of a `Cookie` header.
fn token(cookies: &str) -> Option<&str> {
    cookies.split(';').filter_map(|c| c.trim().split_once('=')).find(|(name, _)| *name == COOKIE).map(|(_, v)| v)
}

/// Compare without giving away, by how long it takes, how much of it matched.
fn same(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    const ME: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 7));

    fn cookie(l: Login) -> String {
        match l {
            Login::Welcome(Some(c)) => c.split(';').next().unwrap().to_string(),
            other => panic!("expected a cookie, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn no_password_lets_everyone_in() {
        let a = Auth::default();
        assert!(!a.required() && a.allows(""));
        assert_eq!(a.log_in("whatever", ME).await, Login::Welcome(None));
    }

    #[tokio::test]
    async fn the_right_password_opens_it_until_it_changes() {
        let a = Auth::default();
        a.set_password("sesame");
        assert!(a.required() && !a.allows("") && !a.allows("neewer_bridge=") && !a.allows("neewer_bridge=0"));
        assert_eq!(a.log_in("sesame ", ME).await, Login::Wrong);
        let c = cookie(a.log_in("sesame", ME).await);
        assert!(a.allows(&c) && a.allows(&format!("theme=dark; {c}; x=y")));
        assert!(!a.allows(&c.to_uppercase()));
        // Setting the same one again (a restart) changes nothing.
        a.set_password("sesame");
        assert!(a.allows(&c));
        let other = cookie(a.log_in("sesame", ME).await);
        assert_ne!(c, other);
        a.log_out(&c);
        assert!(!a.allows(&c) && a.allows(&other));
        a.set_password("changed");
        assert!(!a.allows(&other));
    }

    #[tokio::test]
    async fn wrong_guesses_cost_the_one_who_makes_them_a_second() {
        let a = Auth::default();
        a.set_password("sesame");
        let t = tokio::time::Instant::now();
        let owner = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 8));
        let (first, second, theirs) = tokio::join!(a.log_in("no", ME), a.log_in("sesame", ME), a.log_in("sesame", owner));
        assert_eq!((first, second), (Login::Wrong, Login::TooFast));
        cookie(theirs);
        assert!(t.elapsed() >= WRONG_COSTS);
        cookie(a.log_in("sesame", ME).await);
    }

    #[tokio::test]
    async fn only_so_many_stay_logged_in() {
        let a = Auth::default();
        a.set_password("x");
        let first = cookie(a.log_in("x", ME).await);
        for _ in 0..MAX_LOGINS {
            cookie(a.log_in("x", ME).await);
        }
        assert!(!a.allows(&first));
        assert_eq!(a.lock().logins.len(), MAX_LOGINS);
    }

    /// All machines on a network share the first half of their IPv6 address.
    #[tokio::test]
    async fn a_guesser_does_not_keep_its_neighbours_out() {
        let a = Auth::default();
        a.set_password("sesame");
        for (guesser, owner) in [("fd00::66", "fd00::7"), ("fe80::66", "fe80::7"), ("::ffff:10.0.0.1", "10.0.0.2")] {
            let (_, theirs) =
                tokio::join!(a.log_in("no", guesser.parse().unwrap()), a.log_in("sesame", owner.parse().unwrap()));
            cookie(theirs);
        }
        // The same machine, however its address is written.
        let same = tokio::join!(a.log_in("no", "::ffff:10.0.0.1".parse().unwrap()), a.log_in("no", "10.0.0.1".parse().unwrap()));
        assert_eq!(same, (Login::Wrong, Login::TooFast));
    }

    #[tokio::test]
    async fn guesses_from_ever_new_addresses_have_a_limit() {
        let a = Auth::default();
        a.set_password("sesame");
        let tries = (0..100u32).map(|i| a.log_in("no", IpAddr::V6((u128::from(i) << 64).into())));
        let said = futures::future::join_all(tries).await;
        assert_eq!(said.iter().filter(|l| **l == Login::Wrong).count(), MAX_GUESSING);
        cookie(a.log_in("sesame", ME).await);
    }

    #[test]
    fn comparing_is_exact() {
        assert!(same(b"", b"") && same(b"ab", b"ab"));
        assert!(!same(b"ab", b"abc") && !same(b"ab\0", b"ab") && !same(b"ab", b"aB"));
    }
}
