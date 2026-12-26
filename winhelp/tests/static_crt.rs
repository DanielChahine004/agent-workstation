//! Review 2, R2: the helper carries its C runtime (`.cargo/config.toml`, crt-static), so it starts on a PC without the Visual C++
//! runtime. A dynamically linked build names VCRUNTIME140.dll among its imports.

#[cfg(windows)]
#[test]
fn the_helper_needs_no_visual_cpp_runtime() {
    let exe = std::fs::read(env!("CARGO_BIN_EXE_workstation-helper")).unwrap().to_ascii_lowercase();
    for dll in [&b"vcruntime140"[..], b"msvcp140", b"api-ms-win-crt-"] {
        assert!(!exe.windows(dll.len()).any(|w| w == dll), "the helper imports {}", String::from_utf8_lossy(dll));
    }
}
