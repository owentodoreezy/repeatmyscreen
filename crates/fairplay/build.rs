//! Собирает C-код playfair из third_party/playfair в статическую библиотеку.

fn main() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../third_party/playfair");
    let files = [
        "playfair.c",
        "omg_hax.c",
        "hand_garble.c",
        "modified_md5.c",
        "sap_hash.c",
    ];
    let mut build = cc::Build::new();
    build.include(&dir).warnings(false);
    // В C-коде есть переполнения знаковых целых (нашёл UBSan): делаем их
    // определёнными, чтобы оптимизатор не мог сломать расчёт. MSVC флаг не знает.
    build.flag_if_supported("-fwrapv");
    for f in files {
        let path = dir.join(f);
        println!("cargo:rerun-if-changed={}", path.display());
        build.file(path);
    }
    build.compile("playfair");
    // modified_md5.c использует math.h.
    if std::env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("unix") {
        println!("cargo:rustc-link-lib=m");
    }
}
