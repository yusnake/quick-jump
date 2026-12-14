fn main() {
    println!("cargo:rerun-if-changed=quick-jump-mft.rc");
    println!("cargo:rerun-if-changed=../assets/app.ico");
    embed_resource::compile("quick-jump-mft.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
