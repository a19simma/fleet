//! Compiles `proto/fleet/v1/fleet.proto` and `proto/fleet/v1/enrol.proto` with the vendored `protoc`.

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    config.skip_debug([
        "fleet.v1.PutCredentialRequest",
        "fleet.v1.JobCredential",
        "fleet.v1.PutEnvironmentSecretRequest",
        "fleet.v1.JobEnvironmentSecret",
        "fleet.v1.GetSessionReply",
        "fleet.v1.CreateApiTokenReply",
        "fleet.v1.IssueBoxTokenReply",
        "fleet.v1.EnrolBoxRequest",
        "fleet.v1.EnrolBoxResponse",
        "fleet.v1.CreateDeviceCodeReply",
    ]);
    tonic_prost_build::configure().compile_with_config(
        config,
        &["proto/fleet/v1/fleet.proto", "proto/fleet/v1/enrol.proto"],
        &["proto"],
    )?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
