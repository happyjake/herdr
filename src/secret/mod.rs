//! `herdr secret`: a person hands a value to one command or one settings file,
//! and the caller never sees it.

pub(crate) mod client;
mod mask;
pub(crate) mod run;
pub(crate) mod save;
