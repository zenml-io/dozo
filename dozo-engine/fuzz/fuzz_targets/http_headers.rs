#![no_main]
//! See `dozo_engine::fuzz_api::harness::http_headers` for the input layout and asserted invariants.

libfuzzer_sys::fuzz_target!(|data: &[u8]| dozo_engine::fuzz_api::harness::http_headers(data));
