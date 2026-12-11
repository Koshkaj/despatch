//! What the panel knows about each server's health, and when it should ask again.
//!
//! A check runs when the panel opens, for every server that asks for one. A server that answered
//! within [`FRESH_FOR`] is not asked again, so toggling the panel open and shut does not send a
//! packet each time. A check that fails is tried [`ATTEMPTS`] times in all, [`BACKOFF`] apart,
//! before the server is called unhealthy: one lost packet is not an outage.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use despatch_domain::{HealthCheck, LauncherId, SshLauncher};

/// How many times a check is tried before the server is called unhealthy.
pub const ATTEMPTS: u8 = 3;
/// How long to wait after a failed attempt before the next one.
pub const BACKOFF: Duration = Duration::from_secs(5);
/// How long a verdict stands before opening the panel checks again.
pub const FRESH_FOR: Duration = Duration::from_secs(3 * 60);

/// What a check is aimed at. A verdict only describes the server while this still matches it, so
/// editing the host or the check drops a verdict reached for the old one.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
    pub host: String,
    pub check: HealthCheck,
}

impl Target {
    /// The check `server` asks for, or `None` when its check is switched off.
    #[must_use]
    pub fn of(server: &SshLauncher) -> Option<Self> {
        (server.health_check != HealthCheck::Off).then(|| Self {
            host: server.host.clone(),
            check: server.health_check,
        })
    }
}

/// What a row shows about its server's health.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Badge {
    /// The first check is still running; nothing is known yet.
    Checking,
    Healthy,
    Unhealthy,
}

#[derive(Clone, Debug)]
struct Entry {
    target: Target,
    /// The last finished verdict and when it was reached. Kept while a later round runs, so the
    /// row does not flicker back to "Checking" every few minutes.
    verdict: Option<(bool, Instant)>,
    /// The attempt in flight, if a round is running.
    attempt: Option<u8>,
}

/// One attempt to send to the prober.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attempt {
    pub launcher_id: LauncherId,
    pub target: Target,
    /// Counted from 1.
    pub number: u8,
}

/// The health of every server checked during this run. Nothing here is saved.
#[derive(Debug, Default)]
pub struct HealthBook {
    entries: HashMap<LauncherId, Entry>,
}

impl HealthBook {
    /// Starts a round for every server whose verdict is missing, stale, or about another target,
    /// and returns the first attempt of each. A server already being checked is left to finish.
    pub fn due<'a>(
        &mut self,
        servers: impl IntoIterator<Item = &'a SshLauncher>,
        now: Instant,
    ) -> Vec<Attempt> {
        let mut attempts = Vec::new();
        let mut present = Vec::new();
        for server in servers {
            let Some(target) = Target::of(server) else {
                continue;
            };
            present.push(server.id);
            let entry = self.entries.get(&server.id);
            let start = match entry {
                None => true,
                Some(entry) if entry.target != target => true,
                Some(entry) if entry.attempt.is_some() => false,
                Some(entry) => entry
                    .verdict
                    .is_none_or(|(_, at)| now.saturating_duration_since(at) >= FRESH_FOR),
            };
            if !start {
                continue;
            }
            let verdict = entry
                .filter(|entry| entry.target == target)
                .and_then(|entry| entry.verdict);
            self.entries.insert(
                server.id,
                Entry {
                    target: target.clone(),
                    verdict,
                    attempt: Some(1),
                },
            );
            attempts.push(Attempt {
                launcher_id: server.id,
                target,
                number: 1,
            });
        }
        // Servers that were deleted or stopped asking take their verdicts with them.
        self.entries.retain(|id, _| present.contains(id));
        attempts
    }

    /// Records how `attempt` went. Returns the next attempt when this one failed and tries remain;
    /// the caller sends it after [`BACKOFF`].
    ///
    /// A reply for a target or attempt that is no longer the one in flight is ignored: the server
    /// was edited, or a newer round took over, while the packet was out.
    pub fn record(&mut self, attempt: &Attempt, healthy: bool, now: Instant) -> Option<Attempt> {
        let entry = self.entries.get_mut(&attempt.launcher_id)?;
        if entry.target != attempt.target || entry.attempt != Some(attempt.number) {
            return None;
        }
        if !healthy && attempt.number < ATTEMPTS {
            let next = attempt.number + 1;
            entry.attempt = Some(next);
            return Some(Attempt {
                number: next,
                ..attempt.clone()
            });
        }
        entry.attempt = None;
        entry.verdict = Some((healthy, now));
        None
    }

    /// What the row for `server` shows, or `None` when it asks for no check.
    #[must_use]
    pub fn badge(&self, server: &SshLauncher) -> Option<Badge> {
        let target = Target::of(server)?;
        let entry = self
            .entries
            .get(&server.id)
            .filter(|entry| entry.target == target)?;
        Some(match entry.verdict {
            Some((true, _)) => Badge::Healthy,
            Some((false, _)) => Badge::Unhealthy,
            None => Badge::Checking,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use despatch_domain::{HealthCheck, SshLauncher, SshPort};

    use super::{ATTEMPTS, Attempt, Badge, FRESH_FOR, HealthBook};

    fn server(check: HealthCheck) -> SshLauncher {
        let mut server = SshLauncher::new("API", "api.example.com", "deploy").expect("valid");
        server.health_check = check;
        server
    }

    #[test]
    fn a_server_without_a_check_is_never_checked_and_shows_nothing() {
        let mut book = HealthBook::default();
        let quiet = server(HealthCheck::Off);
        assert_eq!(book.due([&quiet], Instant::now()), [] as [Attempt; 0]);
        assert_eq!(book.badge(&quiet), None);
    }

    #[test]
    fn a_verdict_is_reused_until_it_goes_stale() {
        let mut book = HealthBook::default();
        let api = server(HealthCheck::Icmp);
        let start = Instant::now();

        let attempts = book.due([&api], start);
        assert_eq!(attempts.len(), 1);
        assert_eq!(book.badge(&api), Some(Badge::Checking));
        assert!(
            book.due([&api], start).is_empty(),
            "a check already in flight is not sent twice"
        );

        assert_eq!(book.record(&attempts[0], true, start), None);
        assert_eq!(book.badge(&api), Some(Badge::Healthy));

        let soon = start + FRESH_FOR.saturating_sub(Duration::from_secs(1));
        assert!(
            book.due([&api], soon).is_empty(),
            "a recent verdict is not checked again"
        );

        let later = start + FRESH_FOR;
        assert_eq!(book.due([&api], later).len(), 1);
        assert_eq!(
            book.badge(&api),
            Some(Badge::Healthy),
            "the last verdict stays on screen while it is checked again"
        );
    }

    #[test]
    fn a_failing_server_is_tried_three_times_before_it_is_unhealthy() {
        let mut book = HealthBook::default();
        let api = server(HealthCheck::Icmp);
        let now = Instant::now();

        let mut attempt = book.due([&api], now).remove(0);
        for number in 1..ATTEMPTS {
            assert_eq!(attempt.number, number);
            attempt = book
                .record(&attempt, false, now)
                .expect("another try remains");
            assert_eq!(book.badge(&api), Some(Badge::Checking));
        }
        assert_eq!(attempt.number, ATTEMPTS);
        assert_eq!(book.record(&attempt, false, now), None, "out of tries");
        assert_eq!(book.badge(&api), Some(Badge::Unhealthy));
    }

    #[test]
    fn a_retry_that_succeeds_makes_the_server_healthy() {
        let mut book = HealthBook::default();
        let api = server(HealthCheck::Icmp);
        let now = Instant::now();

        let first = book.due([&api], now).remove(0);
        let second = book.record(&first, false, now).expect("a retry");
        assert_eq!(book.record(&second, true, now), None);
        assert_eq!(book.badge(&api), Some(Badge::Healthy));
    }

    #[test]
    fn editing_the_check_drops_the_old_verdict_and_ignores_late_replies() {
        let mut book = HealthBook::default();
        let mut api = server(HealthCheck::Icmp);
        let now = Instant::now();
        let pinged = book.due([&api], now).remove(0);

        api.health_check = HealthCheck::Tcp {
            port: SshPort::new(8080).expect("valid port"),
        };
        assert_eq!(book.badge(&api), None, "the verdict was for the ping");
        let dialled = book.due([&api], now).remove(0);

        assert_eq!(
            book.record(&pinged, true, now),
            None,
            "a reply for the old target is ignored"
        );
        assert_eq!(book.badge(&api), Some(Badge::Checking));
        book.record(&dialled, false, now);
        assert_eq!(book.badge(&api), Some(Badge::Checking), "still retrying");
    }
}
