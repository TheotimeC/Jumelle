//! Experiment: can Jumelle move sparse files without turning holes into zeros?
//!
//! Self-contained and **not part of the product**: it has its own stdio protocol (never the
//! production wire, ADR 0005), its own peer mode and only touches roots it creates itself
//! under a temp directory. See `docs/measurements/2026-12-14-sparse-transfer.md` for the
//! method and the results.
//!
//! Three transfer variants share one stream layout so they can be compared byte for byte:
//!
//! * [`engine::Mode::Dense`]: today's behaviour. Every logical byte is streamed and written.
//! * [`engine::Mode::ZeroSkip`]: same stream; the receiver turns all-zero chunks into holes.
//!   Needs no negotiation, saves disk but not stream bytes.
//! * [`engine::Mode::Sparse`]: negotiated. The sender streams an extent list and only the
//!   bytes of the data extents.
//!
//! In every variant the hash is BLAKE3 of the *logical* content (holes read as zeros), so it
//! equals the hash a dense copy would have and stays compatible with the hash cache and the
//! agreed state.

pub mod controller;
pub mod engine;
pub mod fixture;
pub mod frame;
pub mod fsx;
pub mod hasher;
pub mod peer;
pub mod probe;
pub mod root;
