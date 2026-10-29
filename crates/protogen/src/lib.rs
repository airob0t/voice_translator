#![forbid(unsafe_code)]
#![allow(clippy::doc_lazy_continuation)]
#![allow(clippy::large_enum_variant)]
#![allow(clippy::derive_partial_eq_without_eq)]

//! Prost-generated protobuf types for the upstream ByteDance ast service.
//!
//! Mirrors the Go `protogen/` tree. Module paths match proto packages
//! (`data.speech.event` → `data::speech::event`, etc.). Convenience aliases
//! (`event`, `common`, `understanding`, `ast`) at the crate root.

pub mod data {
    pub mod speech {
        pub mod event {
            include!(concat!(env!("OUT_DIR"), "/data.speech.event.rs"));
        }
        pub mod common {
            include!(concat!(env!("OUT_DIR"), "/data.speech.common.rs"));
        }
        pub mod understanding {
            include!(concat!(env!("OUT_DIR"), "/data.speech.understanding.rs"));
        }
        pub mod ast {
            include!(concat!(env!("OUT_DIR"), "/data.speech.ast.rs"));
        }
    }
}

pub use data::speech::ast;
pub use data::speech::common;
pub use data::speech::event;
pub use data::speech::understanding;
