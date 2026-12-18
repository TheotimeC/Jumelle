//! A (hostile) peer's answers to `jumelle restore`: the list of kept versions and the
//! reply to a restore request.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::peer_restore(input));
