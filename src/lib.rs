//! pgrs: a PostgreSQL-compatible database server written in Rust.
//!
//! The module layout follows PostgreSQL's backend loosely:
//! lexer/parser (src/backend/parser), planner (optimizer), executor,
//! storage (access/heap, storage, transam) and protocol (libpq/tcop).

pub mod arrays;
pub mod catalog_views;
pub mod ast;
pub mod datetime;
pub mod json;
pub mod regex;
pub mod scram;
pub mod deparse;
pub mod engine;
pub mod error;
pub mod exec_extra;
pub mod executor;
pub mod funcs;
pub mod lexer;
pub mod numeric;
pub mod parser;
pub mod pghash;
pub mod plan;
pub mod planner;
pub mod protocol;
pub mod shape;
pub mod sha256;
pub mod storage;
pub mod types;
