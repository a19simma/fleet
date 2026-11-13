//! S3 spike: render a Svelte 5 SSR bundle through an embedded JS engine and serve it with axum.

pub mod engine;
pub mod page;

#[cfg(any(feature = "v8", feature = "quickjs"))]
pub use engine::Engine;
pub use engine::Rendered;
