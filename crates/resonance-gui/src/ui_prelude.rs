//! Shared GPUI Kit prelude for `resonance-gui`.
//!
//! Re-exports `gpui_kit::*` while restoring Rust's built-in `#[test]` attribute so unit
//! tests across every module can use plain `#[test]` without macro shadowing.

#[allow(unused_imports)]
pub use gpui_kit::*;

#[allow(unused_imports)]
pub use ::core::prelude::v1::test;
