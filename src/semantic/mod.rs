//! Semantic search: Voyage AI embeddings + Qdrant vector storage, layered
//! on top of (never replacing) MongoDB keyword search. See
//! `pipeline::hybrid_search` for how the two are combined, and
//! `pipeline::embed_and_index` for how a page gets a vector in the first
//! place.

pub mod qdrant;
pub mod voyage;

pub use qdrant::QdrantStore;
pub use voyage::{InputType, VoyageClient};

/// The two clients semantic search needs, bundled together since they're
/// only ever used as a pair - embeddings feed Qdrant, and nothing else
/// consumes either on its own.
#[derive(Clone)]
pub struct SemanticServices {
    pub voyage: VoyageClient,
    pub qdrant: QdrantStore,
}
