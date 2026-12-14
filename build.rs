fn main() {
    println!("cargo:rerun-if-changed=assets/quick-jump.rc");
    println!("cargo:rerun-if-changed=assets/app.ico");
    embed_resource::compile("assets/quick-jump.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
