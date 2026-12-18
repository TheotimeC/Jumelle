//! The journal of the agreed state: records after a snapshot, torn or damaged, replayed
//! and recovered as the controller does when it opens a pair's state.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::journal_files(input));
