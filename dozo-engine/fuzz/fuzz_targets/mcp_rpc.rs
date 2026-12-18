#![no_main]
//! See `dozo_engine::fuzz_api::harness::mcp_rpc` for the input layout and asserted invariants.

libfuzzer_sys::fuzz_target!(|data: &[u8]| dozo_engine::fuzz_api::harness::mcp_rpc(data));
