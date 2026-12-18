//! The path parsers: `jumelle-path` (every name from the Linux side goes through it) and
//! the prototype's.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: &[u8]| {
    if let Ok(path) = jumelle_path::TreePath::parse(input, 32768) {
        assert_eq!(path.as_str().as_bytes(), input);
        let (parent, name) = path.split_parent();
        assert!(!name.is_empty() && !name.contains('/'));
        assert!(parent.is_empty() || input.starts_with(parent.as_bytes()));
    }
    if let Ok(path) = jumelle_core::path::TreePath::parse(input, 32768) {
        assert_eq!(path.as_str().as_bytes(), input);
    }
});
