//! Deterministic ELF32 symbol-table fixture; no external executable is run.
use codex_free::{
    config::default_config, exec_sessions::SessionState, tool::Tool,
    tools::analyze_binary::AnalyzeBinary,
};
use serde_json::{Value, json};
fn put16(b: &mut [u8], i: usize, v: u16) {
    b[i..i + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], i: usize, v: u32) {
    b[i..i + 4].copy_from_slice(&v.to_le_bytes());
}
fn fixture() -> Vec<u8> {
    let count = 32768usize;
    let mut b = vec![0; 52 + 4 * 40 + count * 16 + 32];
    let names = 52 + 160 + count * 16;
    b[..7].copy_from_slice(b"\x7fELF\x01\x01\x01");
    put16(&mut b, 16, 1);
    put16(&mut b, 18, 40);
    put32(&mut b, 20, 1);
    put32(&mut b, 32, 52);
    put16(&mut b, 40, 52);
    put16(&mut b, 46, 40);
    put16(&mut b, 48, 4);
    put16(&mut b, 50, 3);
    // Null, text, symbol table and string table.
    let text = 92;
    put32(&mut b, text + 4, 1);
    put32(&mut b, text + 8, 6);
    put32(&mut b, text + 32, 4);
    let sym = 132;
    put32(&mut b, sym + 4, 2);
    put32(&mut b, sym + 16, 212);
    put32(&mut b, sym + 20, (count * 16) as u32);
    put32(&mut b, sym + 24, 3);
    put32(&mut b, sym + 28, 1);
    put32(&mut b, sym + 32, 4);
    put32(&mut b, sym + 36, 16);
    let strtab = 172;
    put32(&mut b, strtab + 4, 3);
    put32(&mut b, strtab + 16, names as u32);
    put32(&mut b, strtab + 20, 32);
    put32(&mut b, strtab + 32, 1);
    b[names + 1..names + 7].copy_from_slice(b"marker");
    for i in 1..count {
        let p = 212 + i * 16;
        put32(&mut b, p, 1);
        put32(&mut b, p + 4, (i * 4) as u32);
        put32(&mut b, p + 8, 4);
        b[p + 12] = 0x12;
        put16(&mut b, p + 14, 1);
    }
    b
}
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let root = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let mut cfg = default_config(root.path().to_path_buf());
    cfg.memory.dir = Some(state.path().to_string_lossy().into_owned());
    cfg.performance.repository_index = true;
    std::fs::write(root.path().join("fixture.elf"), fixture()).unwrap();
    let cache = std::env::args().any(|a| a == "--cached");
    let check = std::env::args().any(|a| a == "--check");
    let addresses: Vec<_> = (1..=32).map(|i| i * 4000u64).collect();
    let session = SessionState::new();
    for _ in 0..if check { 2 } else { 64 } {
        let r = AnalyzeBinary
            .call(
                json!({"path":"fixture.elf","limit":64,"addresses":addresses,"cache":cache}),
                &cfg,
                &session,
            )
            .await;
        assert!(!r.is_error, "{}", r.joined_text());
        let v: Value = serde_json::from_str(&r.joined_text()).unwrap();
        assert_eq!(v["architecture"], "Arm");
        assert_eq!(
            v["address_matches"][31]["nearest_preceding_text_symbol"]["offset"],
            0
        );
        assert_eq!(
            v["address_matches"][31]["nearest_preceding_text_symbol"]["name"],
            "marker"
        );
    }
}
