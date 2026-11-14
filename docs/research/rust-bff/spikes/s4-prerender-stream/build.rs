fn main() {
    connectrpc_build::Config::new()
        .files(&["proto/stream.proto"])
        .includes(&["proto/"])
        .include_file("_connectrpc.rs")
        .compile()
        .expect("compile proto");
}
