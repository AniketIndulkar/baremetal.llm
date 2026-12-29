fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    println!("cargo:rerun-if-changed={dir}/linker.ld");
    println!("cargo:rustc-link-arg=-T{dir}/linker.ld");
    println!("cargo:rustc-link-arg=--gc-sections");

    // BMLLM_MODEL: a GGUF file (absolute path) to put inside the kernel.
    println!("cargo:rerun-if-env-changed=BMLLM_MODEL");
    let model = std::env::var("BMLLM_MODEL").unwrap_or_default();
    let bytes = if model.is_empty() {
        Vec::new()
    } else {
        println!("cargo:rerun-if-changed={model}");
        std::fs::read(&model).expect("BMLLM_MODEL")
    };
    let out = std::env::var("OUT_DIR").expect("OUT_DIR");
    std::fs::write(format!("{out}/model.gguf"), bytes).expect("write model.gguf");
}
