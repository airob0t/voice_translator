use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is not set"),
    );
    let project_root = manifest
        .parent()
        .and_then(|crates_dir| crates_dir.parent())
        .expect("expected crates/protogen to live under the project root");
    let proto_root = project_root.join("protos");
    assert!(
        proto_root.join("common/events.proto").exists(),
        "missing project-local protos directory: {}",
        proto_root.display()
    );

    let protos = [
        proto_root.join("common/events.proto"),
        proto_root.join("common/rpcmeta.proto"),
        proto_root.join("products/understanding/base/au_base.proto"),
        proto_root.join("products/understanding/ast/ast_service.proto"),
    ];

    println!("cargo:rerun-if-changed=build.rs");
    for p in &protos {
        println!("cargo:rerun-if-changed={}", p.display());
        assert!(p.exists(), "missing proto file: {}", p.display());
    }

    let protoc = protoc_bin_vendored::protoc_bin_path().expect("vendored protoc not found");
    let mut cfg = prost_build::Config::new();
    cfg.protoc_executable(protoc);
    cfg.btree_map(["."])
        .compile_protos(&protos, &[proto_root])
        .expect("prost compile failed");
}
