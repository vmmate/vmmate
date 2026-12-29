//! One dialog's wait: request, the broker's acknowledgement, the answer. Platform calls go through
//! [`Mailbox`], so the tests run the whole sequence, broker gone and answers damaged included.

use vmmate_filewire::{ACK_WAIT_MS, Request, Response};

/// How the wait reaches the broker and the app's message loop.
pub trait Mailbox {
    /// The broker's heartbeat is fresh.
    fn broker_alive(&mut self) -> bool;
    /// Publish the request whole (temporary name, then rename). False on failure.
    fn publish(&mut self, id: &str, request: &[u8]) -> bool;
    /// The broker has the request.
    fn acked(&mut self, id: &str) -> bool;
    /// The response, once it is there.
    fn response(&mut self, id: &str) -> Option<Vec<u8>>;
    /// Remove this dialog's files.
    fn clean(&mut self, id: &str);
    /// Keep the app's windows alive for about `ms`.
    fn pump(&mut self, ms: u32);
    /// The app's loop was asked to end (`WM_QUIT`) during a pump: a modal dialog ends at once.
    fn quit_seen(&mut self) -> bool;
}

/// The wait's result.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Picked {
        dir: String,
        names: Vec<String>,
        /// 1-based filter of the pick, 0 when unknown.
        filter: u32,
    },
    Cancelled,
    /// Wine's dialog takes the call: no broker, it went away, the person asked for Windows files,
    /// or the answer was damaged. Wine's dialog sees only this environment, so this is always safe.
    Wine,
}

/// How often the wait looks for the answer.
const STEP_MS: u32 = 20;
/// How many steps between heartbeat checks while the panel is up (about a second).
const STEPS_PER_LIVENESS: u32 = 50;

/// Run one dialog.
pub fn run(m: &mut impl Mailbox, id: &str, request: &Request) -> Outcome {
    if !m.broker_alive() {
        return Outcome::Wine;
    }
    if !m.publish(id, request.encode().as_bytes()) {
        return Outcome::Wine;
    }
    let out = wait(m, id);
    m.clean(id);
    out
}

fn wait(m: &mut impl Mailbox, id: &str) -> Outcome {
    let mut waited = 0;
    while !m.acked(id) {
        if let Some(r) = m.response(id) {
            return outcome_of(&r);
        }
        if waited >= ACK_WAIT_MS {
            return Outcome::Wine;
        }
        m.pump(STEP_MS);
        if m.quit_seen() {
            return Outcome::Cancelled;
        }
        waited += STEP_MS;
    }
    // the panel is up: as long as the person takes, while the broker lives
    let mut steps = 0;
    loop {
        if let Some(r) = m.response(id) {
            return outcome_of(&r);
        }
        steps += 1;
        if steps >= STEPS_PER_LIVENESS {
            steps = 0;
            if !m.broker_alive() {
                // it may have answered just before it went
                return m.response(id).map_or(Outcome::Wine, |r| outcome_of(&r));
            }
        }
        m.pump(STEP_MS);
        if m.quit_seen() {
            // as a modal loop does: the dialog ends as a cancel, and WM_QUIT is posted again
            return Outcome::Cancelled;
        }
    }
}

fn outcome_of(bytes: &[u8]) -> Outcome {
    match Response::parse(bytes) {
        Some(Response::Picked { dir, names, filter }) => Outcome::Picked { dir, names, filter },
        Some(Response::Cancel) => Outcome::Cancelled,
        Some(Response::UseWine) | None => Outcome::Wine,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        alive_for: u32,
        no_publish: bool,
        ack_after: Option<u32>,
        respond_after: Option<(u32, Vec<u8>)>,
        pumps: u32,
        published: Vec<u8>,
        cleaned: bool,
        alive_checks: u32,
        quit_after: Option<u32>,
    }

    impl Mailbox for Fake {
        fn broker_alive(&mut self) -> bool {
            self.alive_checks += 1;
            self.alive_checks <= self.alive_for
        }
        fn publish(&mut self, _id: &str, r: &[u8]) -> bool {
            self.published = r.to_vec();
            !self.no_publish
        }
        fn acked(&mut self, _id: &str) -> bool {
            self.ack_after.is_some_and(|n| self.pumps >= n)
        }
        fn response(&mut self, _id: &str) -> Option<Vec<u8>> {
            match &self.respond_after {
                Some((n, b)) if self.pumps >= *n => Some(b.clone()),
                _ => None,
            }
        }
        fn clean(&mut self, _id: &str) {
            self.cleaned = true;
        }
        fn pump(&mut self, _ms: u32) {
            self.pumps += 1;
        }
        fn quit_seen(&mut self) -> bool {
            self.quit_after.is_some_and(|n| self.pumps >= n)
        }
    }

    const ID: &str = "0123456789abcdef";

    fn picked() -> Vec<u8> {
        Response::Picked {
            dir: "C:\\d".into(),
            names: vec!["a".into()],
            filter: 1,
        }
        .encode()
        .into_bytes()
    }

    #[test]
    fn no_broker_goes_to_wine_without_a_request() {
        let mut m = Fake::default();
        assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Wine);
        assert!(m.published.is_empty());
    }

    #[test]
    fn failed_publish_goes_to_wine() {
        let mut m = Fake {
            alive_for: 9,
            no_publish: true,
            ..Default::default()
        };
        assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Wine);
    }

    #[test]
    fn no_ack_gives_up_and_cleans() {
        let mut m = Fake {
            alive_for: 999,
            ..Default::default()
        };
        assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Wine);
        assert!(m.cleaned);
        assert_eq!(m.pumps, ACK_WAIT_MS / STEP_MS);
    }

    #[test]
    fn a_pick_comes_back_after_a_long_panel() {
        let mut m = Fake {
            alive_for: u32::MAX,
            ack_after: Some(3),
            respond_after: Some((5000, picked())),
            ..Default::default()
        };
        assert_eq!(
            run(&mut m, ID, &Request::default()),
            Outcome::Picked {
                dir: "C:\\d".into(),
                names: vec!["a".into()],
                filter: 1,
            }
        );
        assert!(m.cleaned);
    }

    #[test]
    fn broker_death_during_the_panel_ends_the_wait() {
        let mut m = Fake {
            alive_for: 2,
            ack_after: Some(0),
            ..Default::default()
        };
        assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Wine);
        assert!(m.cleaned);
    }

    #[test]
    fn cancel_wine_and_damage() {
        for (bytes, want) in [
            (Response::Cancel.encode().into_bytes(), Outcome::Cancelled),
            (Response::UseWine.encode().into_bytes(), Outcome::Wine),
            (b"status=picked\n".to_vec(), Outcome::Wine),
            (vec![0xff, 0xfe], Outcome::Wine),
        ] {
            let mut m = Fake {
                alive_for: 9,
                ack_after: Some(0),
                respond_after: Some((0, bytes)),
                ..Default::default()
            };
            assert_eq!(run(&mut m, ID, &Request::default()), want);
        }
    }

    #[test]
    fn wm_quit_ends_the_wait_at_once_as_a_cancel() {
        for ack in [None, Some(0)] {
            let mut m = Fake {
                alive_for: u32::MAX,
                ack_after: ack,
                quit_after: Some(4),
                ..Default::default()
            };
            assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Cancelled);
            assert_eq!(m.pumps, 4, "no pump after the quit");
            assert!(m.cleaned);
        }
    }

    #[test]
    fn a_response_without_an_ack_still_counts() {
        let mut m = Fake {
            alive_for: 9,
            respond_after: Some((1, Response::Cancel.encode().into_bytes())),
            ..Default::default()
        };
        assert_eq!(run(&mut m, ID, &Request::default()), Outcome::Cancelled);
    }
}
