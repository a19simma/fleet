//! Engine abstraction. The `v8` feature wins when both are enabled.

/// Result of one render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Markup for `<head>`.
    pub head: String,
    /// Markup for the app container.
    pub body: String,
}

#[cfg(any(feature = "v8", feature = "quickjs"))]
pub(crate) fn parse(raw: &str) -> Result<Rendered, String> {
    let v: serde_json::Value = serde_json::from_str(raw).map_err(|e| format!("bad json: {e}"))?;
    let take = |k: &str| {
        v[k].as_str().map(str::to_owned).ok_or_else(|| format!("field {k} missing"))
    };
    Ok(Rendered { head: take("head")?, body: take("body")? })
}

#[cfg(feature = "v8")]
mod v8_engine {
    use super::{Rendered, parse};
    use ssr_rs::Ssr;
    use std::sync::Once;

    static PLATFORM: Once = Once::new();

    /// V8 engine through `ssr_rs`. One instance per thread, never `Send`.
    pub struct V8 {
        ssr: Ssr<'static, 'static>,
    }

    impl V8 {
        /// Name used in reports.
        pub const NAME: &'static str = "ssr_rs (V8)";

        /// Evaluate the IIFE bundle in a new isolate.
        pub fn new(source: &str) -> Result<Self, String> {
            PLATFORM.call_once(Ssr::create_platform);
            let ssr = Ssr::from(source.to_owned(), "SSR").map_err(|e| format!("{e:?}"))?;
            Ok(Self { ssr })
        }

        /// Render with props as a JSON string.
        pub fn render(&mut self, props_json: &str) -> Result<Rendered, String> {
            let raw = self
                .ssr
                .render_to_string(Some(props_json))
                .map_err(|e| format!("{e:?}"))?;
            parse(&raw)
        }
    }
}

#[cfg(feature = "quickjs")]
mod quickjs_engine {
    use super::{Rendered, parse};
    use rquickjs::{Context, Function, Runtime};

    /// QuickJS engine through `rquickjs`. One instance per thread.
    pub struct QuickJs {
        _rt: Runtime,
        ctx: Context,
    }

    fn describe(ctx: &rquickjs::Ctx<'_>, e: rquickjs::Error) -> String {
        let caught = ctx.catch();
        format!("{e:?}; caught: {caught:?}")
    }

    impl QuickJs {
        /// Name used in reports.
        pub const NAME: &'static str = "rquickjs (QuickJS)";

        /// Evaluate the IIFE bundle in a new context.
        pub fn new(source: &str) -> Result<Self, String> {
            let rt = Runtime::new().map_err(|e| format!("{e:?}"))?;
            let ctx = Context::full(&rt).map_err(|e| format!("{e:?}"))?;
            ctx.with(|c| {
                c.eval::<(), _>(source.as_bytes().to_vec()).map_err(|e| describe(&c, e))
            })?;
            Ok(Self { _rt: rt, ctx })
        }

        /// Render with props as a JSON string.
        pub fn render(&mut self, props_json: &str) -> Result<Rendered, String> {
            let raw: String = self.ctx.with(|c| {
                let f: Function = c.eval("SSR.render").map_err(|e| describe(&c, e))?;
                f.call((props_json,)).map_err(|e| describe(&c, e))
            })?;
            parse(&raw)
        }
    }
}

#[cfg(feature = "v8")]
pub use v8_engine::V8 as Engine;

#[cfg(all(feature = "quickjs", not(feature = "v8")))]
pub use quickjs_engine::QuickJs as Engine;
