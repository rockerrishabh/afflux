//! Core download engine, SQLite persistence, and protocol traits for Afflux.

pub const ENGINE_NAME: &str = "afflux-core";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_name_is_set() {
        assert_eq!(ENGINE_NAME, "afflux-core");
    }
}
