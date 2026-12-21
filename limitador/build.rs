use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    generate_protobuf()
}

#[cfg(feature = "distributed_storage")]
fn generate_protobuf() -> Result<(), Box<dyn Error>> {
    use std::path::Path;

    let proto_path: &Path = "proto/distributed.proto".as_ref();

    let proto_dir = proto_path
        .parent()
        .expect("proto file should reside in a directory");

    tonic_build::configure()
        .protoc_arg("--experimental_allow_proto3_optional")
        .compile_protos(&[proto_path], &[proto_dir])?;

    Ok(())
}

#[cfg(not(feature = "distributed_storage"))]
fn generate_protobuf() -> Result<(), Box<dyn Error>> {
    Ok(())
}
