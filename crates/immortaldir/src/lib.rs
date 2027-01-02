//! Command-line frontend for reconciling a directory of immortal services.

pub mod cli;

#[cfg(test)]
#[path = "../../immortal-core/tests/support/test_directory.rs"]
mod test_directory;
