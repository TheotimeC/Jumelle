//! The owner and integrity label read from the SDDL of the security descriptor of
//! whatever process holds the daemon's pipe name, a squatter's included.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::sddl_decode(input));
