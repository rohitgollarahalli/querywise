//! Masking of sensitive columns (issue #29). See `rules` for the config.

pub mod rules;
pub use rules::{MaskConfig, MaskFilters, MaskMode};
