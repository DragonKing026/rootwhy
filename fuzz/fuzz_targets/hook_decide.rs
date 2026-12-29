#![no_main]
// PreToolUse JSON from outside -> JSON parse, shell parser. Must never panic.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = rootwhy_core::hook::decide(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = rootwhy_core::hook::blocked_words(text, 0);
    }
});
