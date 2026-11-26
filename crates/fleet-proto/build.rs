//! Compiles `fleet.proto`, `enrol.proto`, `ask.proto` and `own_box.proto` and `push.proto` under `proto/fleet/v1/` with
//! the vendored `protoc`.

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
        "fleet.v1.StartCliLoginReply",
        "fleet.v1.PollCliLoginRequest",
        "fleet.v1.PollCliLoginReply",
        "fleet.v1.ExchangeCliLoginRequest",
        "fleet.v1.ExchangeCliLoginReply",
        "fleet.v1.AddOwnBoxReply",
        "fleet.v1.ExchangeOwnBoxCodeRequest",
        "fleet.v1.ExchangeOwnBoxCodeReply",
        "fleet.v1.RenewOwnBoxTokenRequest",
        "fleet.v1.RenewOwnBoxTokenReply",
    ]);
    tonic_prost_build::configure().compile_with_config(
        config,
        &[
            "proto/fleet/v1/fleet.proto",
            "proto/fleet/v1/enrol.proto",
            "proto/fleet/v1/ask.proto",
            "proto/fleet/v1/own_box.proto",
            "proto/fleet/v1/push.proto",
        ],
        &["proto"],
    )?;
    println!("cargo:rerun-if-changed=proto");
    Ok(())
}
