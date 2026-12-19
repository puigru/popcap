// Hash of the recompiler's sources: generated code cached by the runtime
// (tier-1 code cache) is only reused by the build that produced it.
use std::fs;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=src");
    let mut files: Vec<_> = fs::read_dir("src").unwrap().filter_map(|e| e.ok()).map(|e| e.path()).collect();
    files.sort();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for f in files {
        let name = f.file_name().unwrap().to_string_lossy().into_owned();
        for b in name.bytes().chain(fs::read(Path::new(&f)).unwrap_or_default()) {
            h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }
    println!("cargo:rustc-env=X86JIT_SOURCE_HASH={h:016x}");
}
