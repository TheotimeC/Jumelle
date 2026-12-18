//! The prototype's frame codec (`jumelle-proto`). The real protocol's decoders are
//! fuzzed by `peer_round`, `peer_restore`, `peer_idle` and `saved_files`.
#![no_main]
use libfuzzer_sys::fuzz_target;
use jumelle_proto::decode;

fuzz_target!(|input: &[u8]| {
    if let Ok(Some((frame, used))) = decode(input, 2 << 20) {
        let mut bytes = Vec::new();
        frame.encode(2 << 20, &mut bytes).unwrap();
        assert_eq!(bytes, input[..used]);
    }
});
