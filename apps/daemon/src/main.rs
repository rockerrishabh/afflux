fn main() {
    println!(
        "affluxd (engine={}, ipc=v{})",
        afflux_core::ENGINE_NAME,
        afflux_ipc::PROTOCOL_VERSION
    );
}
