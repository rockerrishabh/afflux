pub mod lock;
pub mod paths;
pub mod protocol;
pub mod transport;

pub use paths::{daemon_endpoint, data_dir, download_dir};

pub use lock::{DataDirLock, LockError};
pub use protocol::{
    CodecError, IpcJobView, IpcRequest, IpcResponse, MAX_IPC_FRAME_BYTES, PROTOCOL_VERSION,
};
pub use transport::{
    IpcEndpoint, ServiceHandler, TransportError, client_roundtrip, client_roundtrip_with_version,
    handle_ipc_stream, handle_service_stream, serve_ipc_endpoint,
};
