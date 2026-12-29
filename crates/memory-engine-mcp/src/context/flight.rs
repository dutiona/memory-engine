//! What session-start reads share across requests (#1237): the claims on the events being read,
//! each own Home's last query vector, and the retrieval each Home has in flight.
//!
//! Starts of new sessions in one Home coalesce: the first boards a flight that runs the seed, the embed and both
//! searches once, under its own deadline and its own fence, writing nothing; every other such read
//! waits on the flight's progress under its own deadline, holds its own claim, and writes
//! its own row through the commit-time check. A finished flight is never boarded again.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use memory_engine::EmbeddingFingerprint;
use tokio::sync::watch;

use super::Progress;

/// The state every session-start read of one server shares.
#[derive(Default)]
pub struct Shared {
    /// The `(machine, event ID)` of every read still running: a second read of one is a
    /// repeated read (ADR-0020 section 3).
    pub(super) reads: Mutex<HashSet<(String, String)>>,
    /// How many of those reads there are, for the nightly job to give way to (#1289).
    pub(super) starts: watch::Sender<usize>,
    /// One slot per own Home: the vector of its last seed. Replacement is the eviction, so the
    /// Home count bounds it; it lives in memory only.
    vectors: Mutex<HashMap<String, Vector>>,
    /// The flight of each route while it runs.
    flights: Mutex<HashMap<Route, Arc<Flight>>>,
}

/// What a flight searches. Starts with the same one share it: those of new sessions in one Home,
/// which said nothing yet.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Route {
    pub own: String,
    pub user: String,
    /// The session that goes on after a compaction or a resume: its own messages are not searched.
    pub going_on: Option<String>,
}

/// A retrieval in flight: whom a joining read waits on.
pub struct Flight {
    progress: watch::Receiver<Progress>,
}

/// How a read boarded its Home's flight.
pub(super) enum Boarded {
    /// A flight ran: wait on its progress.
    Joined(watch::Receiver<Progress>),
    /// No flight ran: this read leads the new one, which it starts with the sender.
    Leads(Arc<Flight>, watch::Sender<Progress>),
}

struct Vector {
    space: EmbeddingFingerprint,
    seed: String,
    values: Arc<[f32]>,
}

impl Shared {
    /// Wait until no session start is being read.
    pub async fn quiet(&self) {
        // The sender lives in `self`, so the wait cannot fail.
        let _ = self.starts.subscribe().wait_for(|n| *n == 0).await;
    }

    /// Wait until a session start is being read.
    pub async fn arrival(&self) {
        let _ = self.starts.subscribe().wait_for(|n| *n > 0).await;
    }

    /// How many waits on the count of starts are pending.
    #[cfg(test)]
    pub fn watchers(&self) -> usize {
        self.starts.receiver_count()
    }

    /// Join the flight of `route`, or lead a new one.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the lookup and the insert hold one lock, so two reads never both lead"
    )]
    pub(super) fn board(&self, route: Route) -> Boarded {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        // A flight whose sender is gone (its task panicked before landing) is replaced.
        if let Some(flight) = flights.get(&route)
            && flight.progress.has_changed().is_ok()
        {
            return Boarded::Joined(flight.progress.clone());
        }
        let (tx, rx) = watch::channel(Progress::default());
        let flight = Arc::new(Flight { progress: rx });
        flights.insert(route, Arc::clone(&flight));
        Boarded::Leads(flight, tx)
    }

    /// Take `flight` off the board, unless another took its place.
    pub(super) fn land(&self, route: &Route, flight: &Arc<Flight>) {
        let mut flights = self.flights.lock().unwrap_or_else(PoisonError::into_inner);
        if flights.get(route).is_some_and(|f| Arc::ptr_eq(f, flight)) {
            flights.remove(route);
        }
    }

    /// The vector `home` last kept for exactly `seed`, embedded in exactly `space`.
    pub(super) fn vector(
        &self,
        home: &str,
        space: &EmbeddingFingerprint,
        seed: &str,
    ) -> Option<Arc<[f32]>> {
        let vectors = self.vectors.lock().unwrap_or_else(PoisonError::into_inner);
        vectors
            .get(home)
            .filter(|v| v.space == *space && v.seed == seed)
            .map(|v| Arc::clone(&v.values))
    }

    /// Keep `vector`, the embedding of `seed` in `space`, as `home`'s, in place of any other.
    pub(super) fn keep_vector(
        &self,
        home: String,
        space: EmbeddingFingerprint,
        seed: String,
        vector: Arc<[f32]>,
    ) {
        self.vectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                home,
                Vector {
                    space,
                    seed,
                    values: vector,
                },
            );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_of_another_space_is_never_reused() {
        let shared = Shared::default();
        let space = EmbeddingFingerprint::new("tei", "m", 4);
        shared.keep_vector(
            "home".into(),
            space.clone(),
            "seed".into(),
            Arc::from([1.0_f32; 4]),
        );
        assert!(shared.vector("home", &space, "seed").is_some());
        let other = EmbeddingFingerprint::new("tei", "other", 4);
        assert!(
            shared.vector("home", &other, "seed").is_none(),
            "another space"
        );
        assert!(
            shared.vector("home", &space, "another seed").is_none(),
            "another seed"
        );
        assert!(
            shared.vector("elsewhere", &space, "seed").is_none(),
            "another Home"
        );
    }

    #[test]
    fn a_flight_whose_task_died_is_led_again() {
        let shared = Shared::default();
        let route = Route {
            own: "home".to_owned(),
            user: "user".to_owned(),
            going_on: None,
        };
        let Boarded::Leads(flight, tx) = shared.board(route.clone()) else {
            panic!("the first read leads")
        };
        assert!(matches!(shared.board(route.clone()), Boarded::Joined(_)));
        // A task that panics drops its sender without landing.
        drop(tx);
        let Boarded::Leads(next, _tx) = shared.board(route.clone()) else {
            panic!("a dead flight is never joined")
        };
        assert!(!Arc::ptr_eq(&flight, &next));
        shared.land(&route, &flight);
        assert!(
            matches!(shared.board(route), Boarded::Joined(_)),
            "the dead flight's landing leaves its successor"
        );
    }

    #[test]
    fn a_session_that_goes_on_never_shares_the_search_of_new_ones() {
        let shared = Shared::default();
        let route = |session: Option<&str>| Route {
            own: "home".to_owned(),
            user: "user".to_owned(),
            going_on: session.map(str::to_owned),
        };
        let sessions = [None, Some("a"), Some("b")];
        let led = sessions.map(|session| match shared.board(route(session)) {
            Boarded::Leads(flight, tx) => (flight, tx),
            Boarded::Joined(_) => panic!("{session:?} joined another's search"),
        });
        for session in sessions {
            assert!(matches!(shared.board(route(session)), Boarded::Joined(_)));
        }
        drop(led);
    }
}
