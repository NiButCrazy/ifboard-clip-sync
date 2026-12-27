fn main() {
    println!("cargo:rerun-if-changed=icon.rc");
    println!("cargo:rerun-if-changed=assets/logo.ico");
    #[cfg(windows)]
    {
        if let Err(e) = embed_resource::compile("icon.rc", embed_resource::NONE).manifest_optional() {
            println!("cargo:warning=embed icon failed (runtime icon still works): {e:?}");
        }
    }
}
