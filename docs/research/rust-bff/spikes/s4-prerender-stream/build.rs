fn main() {
    connectrpc_build::Config::new()
        .files(&["proto/stream.proto", "proto/log.proto"])
        .includes(&["proto/"])
        .include_file("_connectrpc.rs")
        .compile()
        .expect("compile proto");
    tonic_prost_build::configure()
        .compile_protos(&["proto/fleet/v1/fleet.proto"], &["proto/"])
        .expect("compile fleet proto");
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-changed=web/build");
}
