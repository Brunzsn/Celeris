//! Compatibility re-exports: the numeric representation now lives in
//! `levitas-core` so the runtime value/operator foundation does not depend
//! on the syntax front end.

pub use levitas_core::number::{
    float_to_i64, format_number, numbers_cmp, numbers_eq, write_number, Number,
};
