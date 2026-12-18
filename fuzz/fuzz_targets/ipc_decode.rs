//! The daemon IPC: frames a client sends to the daemon, and frames a daemon sends to a
//! client, decoded and served as the named-pipe server and client do.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| jumelle::fuzzing::ipc_decode(input));
