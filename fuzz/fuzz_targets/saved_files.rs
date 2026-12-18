//! The agreed state and the hash cache files, with and without a valid checksum.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::saved_files(input));
