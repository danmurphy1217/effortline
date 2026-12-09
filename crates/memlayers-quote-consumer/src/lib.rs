//! Standalone quote-history consumer comparing `memlayers` vs. a matched
//! `rolling_summary + bounded_search` baseline.
//!
//! Imports `memlayers` solely through its public Rust API with zero host-app dependencies.

pub mod events;
pub mod memlayers_store;
pub mod rolling_summary_store;
pub mod typed_projector;

pub use events::{
    format_quote_event_line, open_wal_connection, AuthoritativeRule, QuoteEvent, QuoteEventKind,
    QuoteEventRow, QuoteSearchHit, QUOTE_SEARCH_MAX_EXCERPT_CHARS, QUOTE_SEARCH_MAX_HITS,
};
pub use memlayers_store::{
    filter_and_build_guarded_llm_mutations, MemlayersQuoteStore, QuoteCachePolicy, QuoteCategory,
    RawLlmQuoteUpdate, EXPLICIT_REGRANT_TAG,
};
pub use rolling_summary_store::{
    PreparedSummaryIndexRebuild, RollingSummaryQuoteStore, SummaryStoreError,
};
pub use typed_projector::project_typed_events;
