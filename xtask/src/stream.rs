//! The stream's serde types, generated with typify from the JSON Schema the Zod schemas export.

use std::path::Path;

use typify::{TypeSpace, TypeSpaceSettings};

pub fn generate(schema_path: &Path) -> String {
    let text = std::fs::read_to_string(schema_path).expect("read stream.schema.json");
    let schema: schemars::schema::RootSchema =
        serde_json::from_str(&text).expect("stream.schema.json is a JSON Schema");
    let settings = TypeSpaceSettings::default();
    let mut space = TypeSpace::new(&settings);
    space.add_root_schema(schema).expect("typify accepts the stream schema");
    let file: syn::File =
        syn::parse2(space.to_stream().expect("typify renders the types")).expect("typify emits valid Rust");
    format!("{}{}", crate::header("crates/vignette-target/schema/stream.schema.json"), prettyplease::unparse(&file))
}
