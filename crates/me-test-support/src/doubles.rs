//! Narrow doubles of the storage port, for tests that must decide when a call answers.

use std::future::Future;
use std::pin::Pin;

use async_trait::async_trait;
use me_storage::{FactFilter, SearchIndex};
use me_types::error::Result;
use me_types::types::FactType;

type Ranked = Result<Vec<(i64, f64)>>;
type Hook<A> = Box<dyn Fn(A) -> Pin<Box<dyn Future<Output = Ranked> + Send>> + Send + Sync>;

/// A [`SearchIndex`] whose two ranked channels run caller-given hooks.
///
/// A test decides when each channel answers and what: the lexical hook gets the query text,
/// the vector hook the embedding. `lexical_count_expired` answers 0.
pub struct GatedIndex {
    lexical: Hook<String>,
    vector: Hook<Vec<f32>>,
}

impl GatedIndex {
    /// A double whose `lexical_search` answers `lexical(text)` and whose `vector_search`
    /// answers `vector(embedding)`.
    #[must_use]
    pub fn new<L, LF, V, VF>(lexical: L, vector: V) -> Self
    where
        L: Fn(String) -> LF + Send + Sync + 'static,
        LF: Future<Output = Ranked> + Send + 'static,
        V: Fn(Vec<f32>) -> VF + Send + Sync + 'static,
        VF: Future<Output = Ranked> + Send + 'static,
    {
        Self {
            lexical: Box::new(move |text| Box::pin(lexical(text))),
            vector: Box::new(move |embedding| Box::pin(vector(embedding))),
        }
    }
}

#[async_trait]
impl SearchIndex for GatedIndex {
    async fn lexical_search(&self, query: &str, _: &FactFilter, _: usize) -> Ranked {
        (self.lexical)(query.to_owned()).await
    }

    async fn vector_search(&self, embedding: &[f32], _: &FactFilter, _: usize) -> Ranked {
        (self.vector)(embedding.to_vec()).await
    }

    async fn lexical_count_expired(
        &self,
        _: &str,
        _: Option<&FactType>,
        _: Option<&[i64]>,
    ) -> Result<usize> {
        Ok(0)
    }
}
