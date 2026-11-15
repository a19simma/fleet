fn main() {
    connectrpc_build::Config::new()
        .files(&["proto/stream.proto", "proto/log.proto"])
        .includes(&["proto/"])
        .include_file("_connectrpc.rs")
        .compile()
        .expect("compile proto");
}
