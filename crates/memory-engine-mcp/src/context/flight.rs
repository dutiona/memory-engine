//! What session-start reads share across requests (#1237): the claims on the events being read,
//! and each own Home's last query vector.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use memory_engine::EmbeddingFingerprint;

/// The state every session-start read of one server shares.
#[derive(Default)]
pub struct Shared {
    /// The `(machine, event ID)` of every read still running: a second read of one is a
    /// repeated read (ADR-0020 section 3).
    pub(super) reads: Mutex<HashSet<(String, String)>>,
    /// One slot per own Home: the vector of its last seed. Replacement is the eviction, so the
    /// Home count bounds it; it lives in memory only.
    vectors: Mutex<HashMap<String, Vector>>,
}

struct Vector {
    space: EmbeddingFingerprint,
    seed: String,
    values: Arc<[f32]>,
}

impl Shared {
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
}
