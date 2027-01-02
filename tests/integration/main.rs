//! Each part against the real thing it talks to: git, a local Vercel Board, and a stand-in for
//! the Termic command line.
#[path = "../support/mod.rs"]
mod support;

mod board;
mod git;
mod keys;
mod termic;
