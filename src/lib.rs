//! sharp-search: an MCP server that searches the web and reads pages as
//! Markdown, including pages behind bot checks. A Rust port of
//! https://github.com/Belluxx/sharp-search.

pub mod address;
pub mod fetch;
pub mod markdown;
pub mod pyjson;
pub mod search;
pub mod server;
pub mod text;
pub mod transport;
