use std::{
    env::{var, var_os},
    fs,
    path::{Path, PathBuf},
};

fn generate_lib_binding(lib_name: &str, allowlist_items: &[&str], rustified_enums: &[&str]) {
    let file_name = format!("ffi_{}.rs", lib_name);
    let out_path = PathBuf::from(var("OUT_DIR").unwrap()).join(&file_name);
    // A copy of the generated bindings, kept in the repository and the
    // published crate for builds without the SDK (docs.rs). CI checks that
    // it matches what bindgen generates from the SDK.
    let checked_in = Path::new("bindings").join(&file_name);

    // docs.rs has no SDK, so neither pkg-config nor the headers.
    if var_os("DOCS_RS").is_some() {
        println!("cargo:rerun-if-changed={}", checked_in.display());
        fs::copy(&checked_in, &out_path)
            .unwrap_or_else(|e| panic!("Couldn't copy {}: {e}", checked_in.display()));
        return;
    }

    let lib = pkg_config::probe_library(lib_name).unwrap();

    let flags = lib
        .include_paths
        .iter()
        .map(|t| format!("-I{}", t.to_str().expect("utf-8?")))
        .collect::<Vec<String>>();

    let mut builder = bindgen::Builder::default()
        .header(format!("wrapper/{}.h", lib_name))
        .clang_args(flags.clone()) //? can't __.* or we kill bindgen internal symbols
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .derive_debug(true)
        .impl_debug(true)
        // Format in-process rather than with whatever rustfmt is installed,
        // so the output, and so the checked-in copy, is the same everywhere.
        .formatter(bindgen::Formatter::Prettyplease);

    for item in allowlist_items {
        builder = builder.allowlist_item(item);
    }

    for item in rustified_enums {
        builder = builder.rustified_enum(item);
    }

    let bindings = builder.generate().expect("fail to generate bindings");

    bindings
        .write_to_file(&out_path)
        .expect("Couldn't write bindings!");

    // RKBLOB_SYS_WRITE_BINDINGS=1 refreshes the checked-in copy. Watching it
    // makes the script rerun whenever the copy is missing or was touched.
    if var_os("RKBLOB_SYS_WRITE_BINDINGS").is_some() {
        println!("cargo:rerun-if-changed={}", checked_in.display());
        fs::create_dir_all("bindings").expect("Couldn't create bindings/");
        fs::copy(&out_path, &checked_in)
            .unwrap_or_else(|e| panic!("Couldn't write {}: {e}", checked_in.display()));
    }
}

fn main() {
    println!("cargo:rerun-if-env-changed=DOCS_RS");
    println!("cargo:rerun-if-env-changed=RKBLOB_SYS_WRITE_BINDINGS");

    #[cfg(feature = "rga")]
    generate_lib_binding(
        "librga",
        &[
            "im.*",
            "importbuffer.*",
            "wrapbuffer.*",
            "releasebuffer_handle",
            ".*Rga.*",
            "IM.*",
            "get_bpp_from_format",
        ],
        &["IM_ERROR_INDEX", "_Rga_SURF_FORMAT", "IM_STATUS"],
    );

    #[cfg(feature = "rkcrypto")]
    generate_lib_binding("rkcrypto", &["rk.*", "RK.*"], &[]);
}
