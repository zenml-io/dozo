#![no_main]
//! See `dozo_engine::fuzz_api::harness::storage_metadata` for the input layout and asserted invariants.

libfuzzer_sys::fuzz_target!(|data: &[u8]| dozo_engine::fuzz_api::harness::storage_metadata(data));
