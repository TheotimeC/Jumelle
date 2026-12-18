//! What waits for the user's decision (`<pair>.decisions`): held deletions and frozen
//! conflicts, as the controller reads them when it opens a pair's state.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::decisions_files(input));
