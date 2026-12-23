//! Pipelines, `COPY` and cursors over the wire protocol.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod client;
mod copy;
mod cursor;
mod pipeline;
mod portal;
mod sequence;
