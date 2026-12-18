//! Everything a (hostile) peer sends during a sync round, as the controller decodes and
//! checks it: reply, identity, manifest, then displacement, move and failure outcomes.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::peer_round(input));
