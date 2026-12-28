//! Masking of sensitive columns (issue #29). See `rules` for the config.

pub mod apply;
mod functions;
pub mod plan;
pub mod rules;
pub(crate) mod special;

#[cfg(test)]
mod plan_tests;

pub use apply::{apply, fits, MaskKey, Outcome};
pub use plan::{plan, Plan};
pub use rules::{MaskConfig, MaskFilters, MaskMode};
