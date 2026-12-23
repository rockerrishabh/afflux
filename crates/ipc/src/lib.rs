//! Length-prefixed JSON IPC protocol and local transport for Afflux.
//!
//! Deliberately has zero dependency on `afflux-core`.

pub const PROTOCOL_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_version_is_positive() {
        assert_eq!(PROTOCOL_VERSION, 1);
    }
}
