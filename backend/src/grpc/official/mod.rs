pub mod events;
pub mod metadata;
pub mod tasks;
pub mod workflow;

#[allow(clippy::result_large_err)] // generated code
pub mod pb {
    tonic::include_proto!("conductor.grpc");
}
