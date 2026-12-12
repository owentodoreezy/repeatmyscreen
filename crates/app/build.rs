//! Значки и сведения о файле для Windows (см. repeatmyscreen.rc).

fn main() {
    println!("cargo:rerun-if-changed=repeatmyscreen.rc");
    println!("cargo:rerun-if-changed=../../assets/repeatmyscreen.ico");
    println!("cargo:rerun-if-changed=../../assets/tray.ico");
    // Без значков программа работает, но в Windows-сборке они должны быть.
    embed_resource::compile("repeatmyscreen.rc", embed_resource::NONE)
        .manifest_required()
        .unwrap();
}
