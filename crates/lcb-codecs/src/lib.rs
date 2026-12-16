//! Public entry points over the enabled, statically linked format set.
pub use lcb_core::*;
use std::sync::OnceLock;

pub fn registry() -> Registry {
    #[allow(unused_mut)]
    let mut registry = Registry::new();
    #[cfg(feature = "rikkahub")]
    lcb_codec_rikkahub::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "kelivo")]
    lcb_codec_kelivo::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "cherry-studio")]
    lcb_codec_cherry_studio::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "chatgpt")]
    lcb_codec_chatgpt::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "deepseek")]
    lcb_codec_deepseek::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "xai")]
    lcb_codec_xai::register(&mut registry).expect("distinct built-in format IDs");
    #[cfg(feature = "claude")]
    lcb_codec_claude::register(&mut registry).expect("distinct built-in format IDs");
    registry
}
fn builtin() -> &'static Registry {
    static BUILTIN: OnceLock<Registry> = OnceLock::new();
    BUILTIN.get_or_init(registry)
}
pub fn formats() -> Vec<Format> {
    builtin().formats()
}
pub fn detect(input: &Input) -> Result<Vec<Detection>, Error> {
    builtin().detect(input)
}
pub fn parse(input: &Input, options: &ParseOptions) -> Result<Document, Error> {
    builtin().parse(input, options)
}
/// Validate target capabilities before staging input.
pub fn validate_write_options(options: &WriteOptions) -> Result<(), Error> {
    builtin().validate_write_options(options)
}
pub fn prepare(
    doc: &Document,
    base: Option<&Document>,
    options: &WriteOptions,
) -> Result<Plan, Error> {
    builtin().prepare(doc, base, options)
}
pub fn write(plan: &Plan, output: Output) -> Result<WriteResult, Error> {
    builtin().write(plan, output)
}
pub fn convert(
    input: &Input,
    parse_options: &ParseOptions,
    base: Option<&Document>,
    options: &WriteOptions,
    output: Output,
) -> Result<WriteResult, Error> {
    builtin().convert(input, parse_options, base, options, output)
}
pub fn render(plan: &Plan) -> Result<Blob, Error> {
    builtin().render(plan)
}
