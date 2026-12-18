//! The peer's magic, then hint and pong frames read by an idle controller (`watch`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::peer_idle(input));
