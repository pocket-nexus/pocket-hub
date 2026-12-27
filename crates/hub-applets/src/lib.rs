//! Applets Pocket Hub compiles from source (docs/CONTROL-API.md §3 Applets).
//!
//! An applet is distributed as source. The computer that installs it compiles
//! it for the devices it is paired with; a device compiles nothing.
//!
//! - [`Toolchain`]: the compiler, a checkout of Pocket Shell at the commit
//!   this Hub names, with PocketJS and the Bun it runs on.
//! - [`Applets`]: the applets installed from source, each with its source tree
//!   and one package per device target, and what a device's store page is
//!   offered of them.
//!
//! What a target is, which applets can run there and how machine code is made
//! are the compiler's knowledge (Pocket Shell `cli/applet.ts`). Hub names a
//! folder and a target and gets a package or a reason.

mod applets;
mod toolchain;

pub use applets::{Applet, Applets, Build, BuildError, BuiltPackage, Stage};
pub use toolchain::{POCKETJS_COMMIT, Ready, SHELL_COMMIT, Toolchain, ToolchainConfig, ToolchainError};
