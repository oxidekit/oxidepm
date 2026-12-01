#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    oxidepm_fuzz::manifest_parse(data);
});
