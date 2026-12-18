fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=yadbc.rc");
        println!("cargo:rerun-if-changed=../../packaging/chocolatey/tools/yadbc.ico");
        embed_resource::compile("yadbc.rc", embed_resource::NONE)
            .manifest_required()
            .expect("embed the yadbc application icon");
    }
}
