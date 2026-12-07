//! Native Rust ACP (Agent Client Protocol) v1 server and CLI for Pickle.
//!
//! Shares [`openpickle_api`] directly with zero Node/Python runtime dependencies and uses an
//! independent rotating login session store so `openpickle` desktop and ACP clients (T3 Code,
//! Zed, Codeg, OpenCode) can stay signed in at the same time.

pub mod acp;
pub mod converter;
pub mod driver;
pub mod format;
pub mod kakao_callback;
pub mod store;
pub mod t3;
