#![cfg(all(windows, target_env = "msvc"))]

#[test]
fn shipped_binaries_need_no_visual_c_runtime() {
    for exe in [
        env!("CARGO_BIN_EXE_santaro"),
        env!("CARGO_BIN_EXE_santaro-router"),
    ] {
        let image = std::fs::read(exe).unwrap().to_ascii_lowercase();
        for library in [b"vcruntime140".as_slice(), b"msvcp140", b"api-ms-win-crt-"] {
            assert!(
                !image.windows(library.len()).any(|part| part == library),
                "{exe} needs {}, which a fresh Windows install may lack",
                String::from_utf8_lossy(library)
            );
        }
    }
}
