//! Compiles the vendored protos and reruns when the embedded web build changes.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    connectrpc_build::Config::new()
        .files(&["proto/log.proto"])
        .includes(&["proto/"])
        .include_file("_connectrpc.rs")
        .compile()?;
    tonic_prost_build::configure().compile_protos(&["proto/fleet/v1/fleet.proto"], &["proto/"])?;
    println!("cargo:rerun-if-changed=proto");
    println!("cargo:rerun-if-changed=web/build");
    Ok(())
}
