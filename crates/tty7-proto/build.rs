use prost::Message;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto");
    let descriptors = protox::compile(
        [
            "proto/model.proto",
            "proto/service.proto",
            "proto/google/rpc/status.proto",
        ],
        ["proto"],
    )?;
    let encoded = descriptors.encode_to_vec();
    std::fs::write(
        std::path::PathBuf::from(std::env::var("OUT_DIR")?).join("descriptor.bin"),
        &encoded,
    )?;
    tonic_prost_build::configure()
        .compile_well_known_types(true)
        .extern_path(".google.protobuf", "::pbjson_types")
        .compile_fds(descriptors)?;
    pbjson_build::Builder::new()
        .register_descriptors(&encoded)?
        .build(&[".tty7.v1", ".google.rpc"])?;
    Ok(())
}
