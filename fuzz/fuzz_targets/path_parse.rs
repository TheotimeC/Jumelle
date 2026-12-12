#![no_main]
use libfuzzer_sys::fuzz_target;
use twinsync_core::path::TreePath;

fuzz_target!(|input: &[u8]| {
    if let Ok(path) = TreePath::parse(input, 32768) {
        assert_eq!(path.as_str().as_bytes(), input);
    }
});
